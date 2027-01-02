//! `vcs-fake` — an in-memory Git host for end-to-end tests and offline development.
//!
//! It behaves like a small GitHub: owners, repos with a default branch and files, blob shas with
//! optimistic concurrency (a stale sha is a conflict, never an overwrite), commits with changed
//! paths, HEAD and compare for the watch. `POST /v1/vcs-fake/push` commits changes to a repo and
//! emits the same `vcs.push` event a real webhook would, so the whole watch path runs.
//!
//! `POST /v1/vcs-fake/grant {account, state, expires_in?}` sets what a person's token looks like
//! to [`VcsProvider::user_grant`] (`connected`, `absent`, `revoked`, `non-expiring`), so the
//! failures of the framework's `getGitHubToken` can be driven end to end (spec 009). By default a
//! person is connected, with a token that expires in eight hours, as a GitHub App's does.
//!
//! **Sources (spec 029 / H08).** Every connection-scoped method of the contract is implemented:
//! branches, tags, trees, blobs, commits, compare, clone credentials (recorded, so a test can
//! assert their scope and expiry), pull requests, author permissions, webhooks, deploy keys and
//! token refresh. Fault injection drives the failure paths: `/push` takes a branch, a message, a
//! truncated or detail-less payload and branch deletion; `/tag` pushes a tag (`vcs.tag`);
//! `/rename` renames or transfers a repository (its id stays); `/revoke` takes a repository away
//! from every connection; `/pull` opens or changes a pull request (`vcs.pull_request`), and
//! `/permission` sets what a login may do; `/faults` makes compare unavailable; `/installations` sets which app
//! installations a person's token lists (the linking proof); `/leases` lists the clone
//! credentials minted (without their secrets). [`scripted::FakeHost`] runs the `vcs-conformance`
//! kit against it.
//!
//! **Public repositories (spec 083 / H62).** A repository is private unless made public
//! (`POST /v1/vcs-fake/repos {name, files, visibility}`, [`Fake::put_repo`],
//! [`Fake::set_private`]). An anonymous read (`Credential::None`) of a private repository answers
//! nothing, as a host's "not found"; `search_public` lists public repositories only. Every
//! `list_tree` and `read_blob` is counted per repository (`GET /v1/vcs-fake/calls?owner=&repo=`,
//! [`Fake::reads`]), so a test proves what a detection read. [`scripted::load_fixture`] reads a
//! fixture directory into the files of a repository.
//!
//! Registers only with `{"enabled": true}` (or `ONE_VCS_FAKE=1`); never in production.

#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        reason = "assertions in tests are the point; a failed expect IS the test failing"
    )
)]

pub mod scripted;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use async_trait::async_trait;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Json, Router};
use ever_one_core::{AccountId, OneError, PendingEvent, WorkspaceId};
use ever_one_db::{DbError, OutboxWriter, PgPool};
use ever_one_http_api::{ApiError, ApiResult, HttpSurface};
use ever_one_plugin_api::{
    Capability, Plugin, PluginContext, PluginId, PluginManifest, PluginResult, Registrar,
    Registration,
};
use ever_one_vcs_api::source::{CLONE_TTL_MAX, TREE_LIMIT_MAX, is_zero_sha, push_payload};
use ever_one_vcs_api::{
    ChangeRequest, ChangeRequestState, ChangedFiles, CloneAuth, CloneCredential, CommitInfo,
    CommitState, CommitStatus, Credential, FileAt, FileChange, HookEvent, HookRef, HostAccount,
    KeyRef, LinkProof, Owner, PULL_REQUEST_EVENT, PUSH_EVENT, PullRequestAction, PullRequestEvent,
    PullRequestInfo, Push, PushDetails, RefInfo, RepoPermission, RepoRef, RepoSummary, SourceCx,
    SourceRepo, TAG_EVENT, TreeEntry, TreeKind, UserGrant, UserLink, VcsProvider, VcsProviders,
    Visibility, with_marker,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The manifest.
pub static MANIFEST: PluginManifest = PluginManifest {
    id: PluginId::new("vcs-fake"),
    name: "Fake Git host (tests)",
    version: "0.1.0",
    description: "An in-memory Git host for tests and offline development.",
    capabilities: &[Capability::PluginRoute, Capability::VcsWrite],
    permissions: &[],
    outbound_hosts: &[],
    env: &["ONE_VCS_FAKE"],
    storage: &[],
};

/// The login every fake token belongs to.
pub const LOGIN: &str = "fake-user";
/// An organisation the fake user belongs to.
pub const ORG: &str = "fake-org";
/// The installation every person's token lists unless `/installations` says otherwise.
pub const INSTALLATION: &str = "fake-installation";
/// A token value the fake refuses (the linking proof's known-bad control).
pub const BAD_TOKEN: &str = "fake-bad-token";

#[derive(Debug, Clone, Default)]
struct Commit {
    sha: String,
    parent: Option<String>,
    changes: ChangedFiles,
    message: String,
    /// The whole tree at this commit: path → content.
    tree: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Default)]
struct Repo {
    /// The stable id a rename or transfer keeps.
    id: u64,
    private: bool,
    head: u64,
    /// `main`'s files with their blob shas (the contents API's view).
    files: BTreeMap<String, (String, String)>,
    commits: Vec<Commit>,
    branches: BTreeMap<String, String>,
    tags: BTreeMap<String, String>,
    pulls: BTreeMap<u64, PullRequestInfo>,
    /// Change requests merged, with the commit the merge made (spec 028 / H07).
    merged: BTreeMap<u64, String>,
    /// Comments left on change requests, by number.
    comments: BTreeMap<u64, Vec<String>>,
    /// The body each change request was opened with, by number.
    bodies: BTreeMap<u64, String>,
    /// Commit statuses, oldest first (spec 033 / H12).
    statuses: Vec<(String, CommitStatus)>,
    /// Feedback comments on pull requests, oldest first: `(id, number, body)`.
    notes: Vec<(u64, u64, String)>,
    /// Deployment reports, oldest first: `(sha, environment, state, url)`.
    deployments: Vec<(String, String, CommitState, Option<String>)>,
    /// Protected branches: they take no commit, as GitHub refuses one (spec 089 / H68).
    protected: HashSet<String>,
}

fn sha(n: u64, salt: &str) -> String {
    format!("{n:08x}{:032x}", fnv(salt))
}

fn fnv(s: &str) -> u128 {
    let mut h: u128 = 0x6c62_272e_07bb_0142_62b8_2175_6295_c58d;
    for b in s.bytes() {
        h ^= u128::from(b);
        h = h.wrapping_mul(0x0000_0000_0100_0000_0000_0000_0000_013B);
    }
    h
}

impl Repo {
    /// A commit on `main` from the contents API's view of its files.
    fn commit(&mut self, changes: ChangedFiles) -> String {
        let tree = self
            .files
            .iter()
            .map(|(p, (c, _))| (p.clone(), c.clone()))
            .collect();
        self.commit_on("main", changes, String::new(), tree)
    }

    /// A commit on `branch` with the whole `tree` it leaves.
    fn commit_on(
        &mut self,
        branch: &str,
        changes: ChangedFiles,
        message: String,
        tree: BTreeMap<String, String>,
    ) -> String {
        self.head += 1;
        let id = sha(self.head, &format!("{branch}{changes:?}{message}"));
        let parent = self
            .branches
            .get(branch)
            .or_else(|| self.branches.get("main"))
            .cloned();
        self.commits.push(Commit {
            sha: id.clone(),
            parent,
            changes,
            message,
            tree,
        });
        self.branches.insert(branch.to_owned(), id.clone());
        id
    }

    /// `main`'s contents view, from `main`'s head tree.
    fn sync_files(&mut self) {
        let head = self.head_sha();
        let tree = self.find(&head).map(|c| c.tree.clone()).unwrap_or_default();
        let n = self.head;
        self.files = tree
            .into_iter()
            .map(|(p, c)| {
                let blob = sha(n, &format!("{p}{c}"));
                (p, (c, blob))
            })
            .collect();
    }

    fn head_sha(&self) -> String {
        self.branches.get("main").cloned().unwrap_or_default()
    }

    fn find(&self, sha: &str) -> Option<&Commit> {
        self.commits.iter().find(|c| c.sha == sha)
    }

    /// The commit a ref names: `refs/heads/x`, `refs/tags/x`, a full commit id, or a bare name
    /// (a branch first, then a tag).
    fn resolve(&self, git_ref: &str) -> Option<String> {
        if let Some(b) = git_ref.strip_prefix("refs/heads/") {
            return self.branches.get(b).cloned();
        }
        if let Some(t) = git_ref.strip_prefix("refs/tags/") {
            return self.tags.get(t).cloned();
        }
        if git_ref.len() == 40 && git_ref.bytes().all(|b| b.is_ascii_hexdigit()) {
            return self.find(git_ref).map(|c| c.sha.clone());
        }
        self.branches
            .get(git_ref)
            .or_else(|| self.tags.get(git_ref))
            .cloned()
    }

    /// The commits from `base` (exclusive) to `head` along `head`'s parents, oldest first;
    /// `None` when `base` is not an ancestor.
    fn range(&self, base: &str, head: &str) -> Option<Vec<&Commit>> {
        let mut out = Vec::new();
        let mut at = Some(head.to_owned());
        while let Some(sha) = at {
            if sha == base {
                out.reverse();
                return Some(out);
            }
            let commit = self.find(&sha)?;
            out.push(commit);
            at = commit.parent.as_deref().map(ToOwned::to_owned);
        }
        None
    }
}

/// One fake host per process, like one GitHub: every app instance (several run side by side in
/// the end-to-end tests, sharing a database) sees the same repos.
fn shared_state() -> Arc<Mutex<State_>> {
    static STATE: std::sync::OnceLock<Arc<Mutex<State_>>> = std::sync::OnceLock::new();
    STATE
        .get_or_init(|| Arc::new(Mutex::new(State_::default())))
        .clone()
}

#[derive(Default)]
struct State_ {
    repos: HashMap<(String, String), Repo>,
    /// What each person's token looks like (absent: connected, eight hours).
    grants: HashMap<String, (GrantState, Option<i64>)>,
    /// The app installations each person's token lists (absent: [`INSTALLATION`]).
    installations: HashMap<String, Vec<String>>,
    /// Repositories no connection may read any more (by id).
    revoked: HashSet<u64>,
    /// Compare answers "unavailable".
    compare_down: bool,
    /// Every clone credential minted.
    leases: Vec<Lease>,
    /// Webhooks and deploy keys registered, by repository id.
    hooks: Vec<(u64, Vec<HookEvent>)>,
    keys: Vec<(u64, String, bool)>,
    /// What a login may do (absent: admin for [`LOGIN`], read for anyone else).
    permissions: HashMap<String, RepoPermission>,
    /// How many times `author_permission` was asked (spec 029 / H08: once per head commit).
    permission_calls: u64,
    /// File API reads per repository id (spec 083 / H62).
    reads: HashMap<u64, Reads>,
    /// Repositories (by id) whose host answers a connection with an outage (`/unavailable`).
    unavailable: HashSet<u64>,
    next_repo_id: u64,
    /// The last feedback comment id (host-wide, like a host's).
    next_note: u64,
}

/// How often a repository was read through the file API, as `/calls` reports it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct Reads {
    /// `list_tree` calls.
    pub tree: u64,
    /// `read_blob` calls.
    pub blob: u64,
    /// Bytes the `read_blob` calls answered.
    pub bytes: u64,
}

/// A clone credential the fake minted, as `/leases` reports it (no secret).
#[derive(Debug, Clone, Serialize)]
pub struct Lease {
    /// The connection that asked.
    pub connection: String,
    /// The one repository it opens.
    pub repository: String,
    /// Read-only?
    pub read_only: bool,
    /// Seconds it lives.
    pub ttl_seconds: i64,
    /// The token's last eight characters (enough to find it in a planted-token scan).
    pub token_tail: String,
}

/// A person's connection, as `/grant` sets it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
enum GrantState {
    /// Connected; the token expires (eight hours, or `expires_in` seconds).
    Connected,
    /// Never connected (or disconnected).
    Absent,
    /// The host refused the stored credential: the person must reconnect.
    Revoked,
    /// Connected with a token that never expires (an OAuth App).
    NonExpiring,
}

/// How long a fake user token lives by default (a GitHub App's user tokens: eight hours).
const TOKEN_SECONDS: i64 = 8 * 3600;

/// The fake host.
#[derive(Clone)]
pub struct Fake {
    state: Arc<Mutex<State_>>,
    /// The outbox writer's pool (the HTTP routes); `None` for a host used without a database
    /// (the conformance kit).
    pool: Option<PgPool>,
}

impl Fake {
    /// The process's fake host without a database: its routes cannot emit events, every
    /// provider method works.
    #[must_use]
    pub fn detached() -> Self {
        Self {
            state: shared_state(),
            pool: None,
        }
    }

    fn with<T>(&self, f: impl FnOnce(&mut State_) -> T) -> T {
        f(&mut self.state.lock().unwrap_or_else(PoisonError::into_inner))
    }

    fn grant_of(&self, account: AccountId) -> (GrantState, Option<i64>) {
        self.with(|s| {
            s.grants
                .get(&account.to_string())
                .copied()
                .unwrap_or((GrantState::Connected, None))
        })
    }

    fn summary(owner: &str, name: &str, repo: &Repo) -> RepoSummary {
        RepoSummary {
            owner: owner.to_owned(),
            name: name.to_owned(),
            private: repo.private,
            default_branch: "main".into(),
            html_url: format!("https://fake.example/{owner}/{name}"),
        }
    }

    fn source_repo(owner: &str, name: &str, repo: &Repo) -> SourceRepo {
        SourceRepo {
            owner: owner.to_owned(),
            name: name.to_owned(),
            external_id: Some(repo.id.to_string()),
            default_branch: "main".into(),
            private: repo.private,
            html_url: Some(format!("https://fake.example/{owner}/{name}")),
        }
    }

    /// Creates a repository holding `files` on `main` in one commit (the scripted host's way in).
    ///
    /// # Errors
    /// [`OneError::Conflict`] when the name is taken.
    pub fn create_with(
        &self,
        owner: &str,
        name: &str,
        files: &[(&str, &str)],
    ) -> Result<RepoRef, OneError> {
        self.with(|s| {
            let k = (owner.to_lowercase(), name.to_lowercase());
            if s.repos.contains_key(&k) {
                return Err(OneError::Conflict(format!("{owner}/{name} already exists")));
            }
            s.next_repo_id += 1;
            let mut repo = Repo {
                id: 1_000_000 + s.next_repo_id,
                private: true,
                ..Repo::default()
            };
            let mut changes = ChangedFiles::default();
            for (path, content) in files {
                repo.files.insert(
                    (*path).to_owned(),
                    ((*content).to_owned(), sha(0, &format!("{path}{content}"))),
                );
                changes.added.push((*path).to_owned());
            }
            let tree = repo
                .files
                .iter()
                .map(|(p, (c, _))| (p.clone(), c.clone()))
                .collect();
            repo.commit_on("main", changes, "initial commit".into(), tree);
            s.repos.insert(k, repo);
            Ok(RepoRef {
                host: "fake".into(),
                owner: owner.to_owned(),
                repo: name.to_owned(),
            })
        })
    }

    /// Commits `changes` on `branch` (created from `main` when absent); `(before, head, changed)`.
    ///
    /// # Errors
    /// [`OneError::NotFound`] for an unknown repository.
    pub fn commit_to(
        &self,
        repo: &RepoRef,
        branch: &str,
        changes: &BTreeMap<String, Option<String>>,
        message: &str,
    ) -> Result<(String, String, ChangedFiles), OneError> {
        self.with(|s| {
            let r = s
                .repos
                .get_mut(&key(repo))
                .ok_or_else(|| OneError::not_found(repo.full_name()))?;
            let before = r
                .branches
                .get(branch)
                .cloned()
                .unwrap_or_else(|| "0".repeat(40));
            let start = r
                .branches
                .get(branch)
                .or_else(|| r.branches.get("main"))
                .and_then(|sha| r.find(sha))
                .map(|c| c.tree.clone())
                .unwrap_or_default();
            let mut tree = start;
            let mut diff = ChangedFiles::default();
            for (path, content) in changes {
                match content {
                    Some(c) => {
                        if tree.insert(path.clone(), c.clone()).is_some() {
                            diff.modified.push(path.clone());
                        } else {
                            diff.added.push(path.clone());
                        }
                    }
                    None => {
                        if tree.remove(path).is_some() {
                            diff.removed.push(path.clone());
                        }
                    }
                }
            }
            if branch == "main" {
                for (path, content) in changes {
                    match content {
                        Some(c) => {
                            let blob = sha(r.head + 1, &format!("{path}{c}"));
                            r.files.insert(path.clone(), (c.clone(), blob));
                        }
                        None => {
                            r.files.remove(path);
                        }
                    }
                }
            }
            let head = r.commit_on(branch, diff.clone(), message.to_owned(), tree);
            Ok((before, head, diff))
        })
    }

    /// Merges change request `number` the way a person would on the host: its head's tree
    /// becomes the base branch's in one merge commit (spec 028 / H07: a `GitOps` proposal merged).
    ///
    /// # Errors
    /// Not found for an unknown repository or change request; conflict when it is not open.
    pub fn merge_change_request(&self, repo: &RepoRef, number: u64) -> Result<String, OneError> {
        self.with(|s| {
            let r = s
                .repos
                .get_mut(&key(repo))
                .ok_or_else(|| OneError::not_found(repo.full_name()))?;
            let pull = r
                .pulls
                .get(&number)
                .cloned()
                .ok_or_else(|| OneError::not_found(format!("change request #{number}")))?;
            if pull.state != "open" {
                return Err(OneError::Conflict(format!(
                    "change request #{number} is {}",
                    pull.state
                )));
            }
            let head = r
                .branches
                .get(&pull.head_ref)
                .cloned()
                .ok_or_else(|| OneError::not_found(format!("branch {}", pull.head_ref)))?;
            let tree = r.find(&head).map(|c| c.tree.clone()).unwrap_or_default();
            let base = r.branches.get(&pull.base_ref).cloned().unwrap_or_default();
            let changes = r
                .find(&base)
                .map(|c| diff(&c.tree, &tree))
                .unwrap_or_default();
            let sha = r.commit_on(
                &pull.base_ref,
                changes,
                format!("Merge #{number}: {}", pull.title),
                tree,
            );
            if pull.base_ref == "main" {
                r.sync_files();
            }
            if let Some(p) = r.pulls.get_mut(&number) {
                p.state = "merged".into();
            }
            r.merged.insert(number, sha.clone());
            Ok(sha)
        })
    }

    /// The comments left on change request `number`.
    #[must_use]
    pub fn change_request_comments(&self, repo: &RepoRef, number: u64) -> Vec<String> {
        self.with(|s| {
            s.repos
                .get(&key(repo))
                .and_then(|r| r.comments.get(&number).cloned())
                .unwrap_or_default()
        })
    }

    /// The body change request `number` was opened with (`None` when absent).
    #[must_use]
    pub fn change_request_body(&self, repo: &RepoRef, number: u64) -> Option<String> {
        self.with(|s| {
            s.repos
                .get(&key(repo))
                .and_then(|r| r.bodies.get(&number).cloned())
        })
    }

    /// Every file of `repo` at `git_ref` (a branch, a tag or a commit), path → content; empty for
    /// an unknown repository or ref.
    #[must_use]
    pub fn files_at(&self, repo: &RepoRef, git_ref: &str) -> BTreeMap<String, String> {
        self.with(|s| {
            s.repos
                .get(&key(repo))
                .and_then(|r| {
                    r.resolve(git_ref)
                        .and_then(|sha| r.find(&sha).map(|c| c.tree.clone()))
                })
                .unwrap_or_default()
        })
    }

    /// The change requests (pull requests) of `repo`, by number.
    #[must_use]
    pub fn change_requests(&self, repo: &RepoRef) -> Vec<PullRequestInfo> {
        self.with(|s| {
            s.repos
                .get(&key(repo))
                .map(|r| r.pulls.values().cloned().collect())
                .unwrap_or_default()
        })
    }

    /// How many commits `repo` holds on every branch (0 for an unknown repository): a test that
    /// must write nothing compares it before and after.
    #[must_use]
    pub fn commit_count(&self, repo: &RepoRef) -> usize {
        self.with(|s| s.repos.get(&key(repo)).map_or(0, |r| r.commits.len()))
    }

    /// The repository, when the connection may write to it.
    fn writable(&self, cx: &SourceCx, repo: &RepoRef) -> Result<(), OneError> {
        Self::refuse_bad(cx)?;
        if cx.credential == Credential::None {
            return Err(OneError::forbidden(
                "an anonymous connection cannot write".to_owned(),
            ));
        }
        self.readable(cx, repo, |_| ())?
            .ok_or_else(|| OneError::not_found(repo.full_name()))
    }

    /// Opens a pull request from `head` into `main`, written by `author` (a script's or a
    /// test's, not Ever One's); its number.
    ///
    /// # Errors
    /// [`OneError::NotFound`] for an unknown repository or branch.
    pub fn open_pull_by(&self, repo: &RepoRef, head: &str, author: &str) -> Result<u64, OneError> {
        self.with(|s| {
            let r = s
                .repos
                .get_mut(&key(repo))
                .ok_or_else(|| OneError::not_found(repo.full_name()))?;
            let head_sha = r
                .branches
                .get(head)
                .cloned()
                .ok_or_else(|| OneError::not_found(format!("branch {head}")))?;
            let number = r.pulls.keys().max().copied().unwrap_or(0) + 1;
            r.pulls.insert(
                number,
                PullRequestInfo {
                    number,
                    title: format!("{head} into main"),
                    state: "open".into(),
                    head_sha,
                    head_ref: head.to_owned(),
                    head_repo: repo.full_name(),
                    base_ref: "main".into(),
                    from_fork: false,
                    author_login: author.to_owned(),
                    draft: false,
                    labels: Vec::new(),
                },
            );
            Ok(number)
        })
    }

    /// The newest status per context on commit `sha` (spec 033 / H12), by context.
    #[must_use]
    pub fn statuses(&self, repo: &RepoRef, sha: &str) -> Vec<CommitStatus> {
        self.with(|s| {
            let mut newest: BTreeMap<String, CommitStatus> = BTreeMap::new();
            for (at, status) in s.repos.get(&key(repo)).map_or(&[][..], |r| &r.statuses) {
                if at == sha {
                    newest.insert(status.context.clone(), status.clone());
                }
            }
            newest.into_values().collect()
        })
    }

    /// The feedback comments on pull request `number`, oldest first.
    #[must_use]
    pub fn pr_comments(&self, repo: &RepoRef, number: u64) -> Vec<String> {
        self.with(|s| {
            s.repos.get(&key(repo)).map_or_else(Vec::new, |r| {
                r.notes
                    .iter()
                    .filter(|(_, n, _)| *n == number)
                    .map(|(_, _, body)| body.clone())
                    .collect()
            })
        })
    }

    /// The deployment reports on commit `sha`, oldest first: `(environment, state, url)`.
    #[must_use]
    pub fn deployments(
        &self,
        repo: &RepoRef,
        sha: &str,
    ) -> Vec<(String, CommitState, Option<String>)> {
        self.with(|s| {
            s.repos.get(&key(repo)).map_or_else(Vec::new, |r| {
                r.deployments
                    .iter()
                    .filter(|(at, ..)| at == sha)
                    .map(|(_, env, state, url)| (env.clone(), *state, url.clone()))
                    .collect()
            })
        })
    }

    /// Points `tag` at `sha` (the head of `main` when `None`); the commit.
    ///
    /// # Errors
    /// [`OneError::NotFound`] for an unknown repository or commit.
    pub fn tag_at(&self, repo: &RepoRef, tag: &str, at: Option<&str>) -> Result<String, OneError> {
        self.with(|s| {
            let r = s
                .repos
                .get_mut(&key(repo))
                .ok_or_else(|| OneError::not_found(repo.full_name()))?;
            let target = match at {
                Some(sha) => r
                    .find(sha)
                    .map(|c| c.sha.clone())
                    .ok_or_else(|| OneError::not_found("commit"))?,
                None => r.head_sha(),
            };
            r.tags.insert(tag.to_owned(), target.clone());
            Ok(target)
        })
    }

    /// The clone credentials minted so far.
    #[must_use]
    pub fn leases(&self) -> Vec<Lease> {
        self.with(|s| s.leases.clone())
    }

    /// Reads a repository as `cx`: `Forbidden` when access was revoked, `None` when it does not
    /// exist, or when it is private and `cx` is anonymous (as a host answers: "not found").
    fn readable<T>(
        &self,
        cx: &SourceCx,
        repo: &RepoRef,
        f: impl FnOnce(&Repo) -> T,
    ) -> Result<Option<T>, OneError> {
        let anonymous = cx.credential == Credential::None;
        self.with(|s| match s.repos.get(&key(repo)) {
            Some(r) if anonymous && r.private => Ok(None),
            Some(r) if s.revoked.contains(&r.id) => Err(OneError::forbidden(format!(
                "the connection can no longer read {}",
                repo.full_name()
            ))),
            Some(r) => Ok(Some(f(r))),
            None => Ok(None),
        })
    }

    /// Counts a read of `repo` (whatever it answered) in `/calls`.
    fn count(&self, repo: &RepoRef, tree: u64, blob: u64, bytes: u64) {
        self.with(|s| {
            if let Some(id) = s.repos.get(&key(repo)).map(|r| r.id) {
                let reads = s.reads.entry(id).or_default();
                reads.tree += tree;
                reads.blob += blob;
                reads.bytes += bytes;
            }
        });
    }

    /// How often `repo` was read through the file API (`list_tree`, `read_blob`) and how many
    /// bytes those reads answered (spec 083 / H62: detection's read budget is checked on these).
    #[must_use]
    pub fn reads(&self, repo: &RepoRef) -> Reads {
        self.with(|s| {
            s.repos
                .get(&key(repo))
                .and_then(|r| s.reads.get(&r.id).copied())
                .unwrap_or_default()
        })
    }

    /// Creates a repository holding `files` on `main` in one commit, public or private (spec 083 /
    /// H62: anonymous reads see public ones only).
    ///
    /// # Errors
    /// [`OneError::Conflict`] when the name is taken; [`OneError::Invalid`] for a path that is
    /// empty, absolute or climbs out of the repository.
    pub fn put_repo(
        &self,
        owner: &str,
        name: &str,
        files: &BTreeMap<String, String>,
        visibility: Visibility,
    ) -> Result<RepoRef, OneError> {
        for path in files.keys() {
            if path.is_empty()
                || path.starts_with('/')
                || path.contains('\\')
                || path
                    .split('/')
                    .any(|seg| seg.is_empty() || seg == "." || seg == "..")
            {
                return Err(OneError::invalid(format!(
                    "`{path}` is not a repository path"
                )));
            }
        }
        let list: Vec<(&str, &str)> = files
            .iter()
            .map(|(p, c)| (p.as_str(), c.as_str()))
            .collect();
        let created = self.create_with(owner, name, &list)?;
        self.set_private(&created, visibility == Visibility::Private)?;
        Ok(created)
    }

    /// Protects `branch` of `repo`: a commit to it is refused as GitHub refuses one (a conflict,
    /// and the branch does not move), so a writer opens a pull request instead.
    ///
    /// # Errors
    /// [`OneError::NotFound`] for an unknown repository.
    pub fn protect(&self, repo: &RepoRef, branch: &str) -> Result<(), OneError> {
        self.with(|s| {
            let r = s
                .repos
                .get_mut(&key(repo))
                .ok_or_else(|| OneError::not_found(repo.full_name()))?;
            r.protected.insert(branch.to_owned());
            Ok(())
        })
    }

    /// Makes a repository private or public.
    ///
    /// # Errors
    /// [`OneError::NotFound`] for an unknown repository.
    pub fn set_private(&self, repo: &RepoRef, private: bool) -> Result<(), OneError> {
        self.with(|s| {
            let r = s
                .repos
                .get_mut(&key(repo))
                .ok_or_else(|| OneError::not_found(repo.full_name()))?;
            r.private = private;
            Ok(())
        })
    }

    fn refuse_bad(cx: &SourceCx) -> Result<(), OneError> {
        match &cx.credential {
            Credential::Token { value, .. } if value == BAD_TOKEN => Err(OneError::forbidden(
                "the host refused the connection's token (reconnect)",
            )),
            _ => Ok(()),
        }
    }
}

/// What changes from tree `a` to tree `b`.
fn diff(a: &BTreeMap<String, String>, b: &BTreeMap<String, String>) -> ChangedFiles {
    let mut out = ChangedFiles::default();
    for (path, content) in b {
        match a.get(path) {
            None => out.added.push(path.clone()),
            Some(before) if before != content => out.modified.push(path.clone()),
            Some(_) => {}
        }
    }
    out.removed = a.keys().filter(|p| !b.contains_key(*p)).cloned().collect();
    out
}

fn key(repo: &RepoRef) -> (String, String) {
    (repo.owner.to_lowercase(), repo.repo.to_lowercase())
}

fn tree_entries(tree: &BTreeMap<String, String>, path: &str, limit: usize) -> Vec<TreeEntry> {
    let prefix = path.trim_matches('/');
    let under = |p: &str| prefix.is_empty() || p.starts_with(&format!("{prefix}/"));
    let mut dirs = std::collections::BTreeSet::new();
    let mut out = Vec::new();
    for (p, content) in tree {
        if !under(p) {
            continue;
        }
        let mut at = 0;
        while let Some(i) = p[at..].find('/') {
            let dir = &p[..at + i];
            if under(dir) && dir != prefix {
                dirs.insert(dir.to_owned());
            }
            at += i + 1;
        }
        out.push(TreeEntry {
            path: p.clone(),
            kind: TreeKind::File,
            size: u64::try_from(content.len()).ok(),
        });
    }
    out.extend(dirs.into_iter().map(|d| TreeEntry {
        path: d,
        kind: TreeKind::Dir,
        size: None,
    }));
    out.sort_by(|a, b| a.path.cmp(&b.path));
    out.truncate(limit.min(TREE_LIMIT_MAX));
    out
}

#[async_trait]
impl VcsProvider for Fake {
    fn id(&self) -> &'static str {
        "fake"
    }

    fn label(&self) -> &'static str {
        "Fake Git"
    }

    /// `https://fake.example/owner/name` (the fake's own browser addresses), with or without
    /// `.git`.
    fn parse_url(&self, url: &str) -> Option<RepoRef> {
        let rest = url
            .trim()
            .trim_end_matches('/')
            .strip_prefix("https://fake.example/")?;
        let rest = rest.strip_suffix(".git").unwrap_or(rest);
        let (owner, repo) = rest.split_once('/')?;
        (!owner.is_empty() && !repo.is_empty() && !repo.contains('/')).then(|| RepoRef {
            host: "fake".into(),
            owner: owner.to_owned(),
            repo: repo.to_owned(),
        })
    }

    async fn user_token(&self, account: AccountId) -> Result<Option<String>, OneError> {
        Ok(self
            .user_grant(account, time::Duration::minutes(5))
            .await?
            .map(|g| g.token))
    }

    async fn user_grant(
        &self,
        account: AccountId,
        _min_valid: time::Duration,
    ) -> Result<Option<UserGrant>, OneError> {
        let (state, expires_in) = self.grant_of(account);
        let grant = |expires_at| UserGrant {
            token: format!("fake:{account}"),
            login: Some(LOGIN.into()),
            expires_at,
        };
        match state {
            GrantState::Connected => Ok(Some(grant(Some(
                time::OffsetDateTime::now_utc()
                    + time::Duration::seconds(expires_in.unwrap_or(TOKEN_SECONDS)),
            )))),
            GrantState::Absent => Ok(None),
            GrantState::Revoked => Err(OneError::forbidden(
                "reconnect GitHub (the host refused the stored refresh token)",
            )),
            GrantState::NonExpiring => Ok(Some(grant(None))),
        }
    }

    async fn user_link(&self, account: AccountId) -> Result<Option<UserLink>, OneError> {
        let (state, expires_in) = self.grant_of(account);
        let link = |expires_at, renewable| UserLink {
            login: LOGIN.into(),
            expires_at,
            renewable,
        };
        Ok(match state {
            GrantState::Absent => None,
            GrantState::NonExpiring => Some(link(None, false)),
            // Storage cannot tell a refresh token the host will refuse: like GitHub's, it says
            // connected, and `user_grant` answers the refusal.
            GrantState::Connected | GrantState::Revoked => Some(link(
                Some(
                    time::OffsetDateTime::now_utc()
                        + time::Duration::seconds(expires_in.unwrap_or(TOKEN_SECONDS)),
                ),
                true,
            )),
        })
    }

    async fn whoami(&self, _token: &str) -> Result<HostAccount, OneError> {
        Ok(HostAccount {
            id: "1".into(),
            login: LOGIN.into(),
            avatar_url: None,
        })
    }

    async fn owners(&self, _token: &str) -> Result<Vec<Owner>, OneError> {
        Ok(vec![
            Owner {
                login: LOGIN.into(),
                kind: "user".into(),
            },
            Owner {
                login: ORG.into(),
                kind: "organization".into(),
            },
        ])
    }

    async fn repos(&self, _token: &str, owner: &str) -> Result<Vec<RepoSummary>, OneError> {
        Ok(self.with(|s| {
            s.repos
                .iter()
                .filter(|((o, _), _)| o.eq_ignore_ascii_case(owner))
                .map(|((o, n), r)| Self::summary(o, n, r))
                .collect()
        }))
    }

    async fn repo(&self, _token: &str, repo: &RepoRef) -> Result<Option<RepoSummary>, OneError> {
        Ok(self.with(|s| {
            s.repos
                .get(&key(repo))
                .map(|r| Self::summary(&repo.owner, &repo.repo, r))
        }))
    }

    async fn branches(&self, _token: &str, repo: &RepoRef) -> Result<Vec<String>, OneError> {
        Ok(self.with(|s| {
            s.repos
                .get(&key(repo))
                .map(|r| r.branches.keys().cloned().collect())
                .unwrap_or_default()
        }))
    }

    async fn create_repo(
        &self,
        _token: &str,
        owner: &str,
        name: &str,
        private: bool,
    ) -> Result<RepoSummary, OneError> {
        let readme = format!("# {name}\n");
        let created = self.create_with(owner, name, &[("README.md", &readme)])?;
        self.with(|s| {
            let r = s
                .repos
                .get_mut(&key(&created))
                .ok_or_else(|| OneError::internal("the repo just created"))?;
            r.private = private;
            Ok(Self::summary(owner, name, r))
        })
    }

    async fn read_file(
        &self,
        _token: &str,
        repo: &RepoRef,
        path: &str,
        _ref: &str,
    ) -> Result<Option<FileAt>, OneError> {
        Ok(self.with(|s| {
            s.repos.get(&key(repo)).and_then(|r| {
                r.files.get(path).map(|(content, sha)| FileAt {
                    content: content.clone(),
                    sha: sha.clone(),
                })
            })
        }))
    }

    async fn write_file(
        &self,
        _token: &str,
        repo: &RepoRef,
        path: &str,
        content: &str,
        _message: &str,
        _branch: &str,
        prior_sha: Option<&str>,
    ) -> Result<String, OneError> {
        self.with(|s| {
            let r = s
                .repos
                .get_mut(&key(repo))
                .ok_or_else(|| OneError::not_found(repo.full_name()))?;
            let current = r.files.get(path).map(|(_, sha)| sha.clone());
            if current.as_deref() != prior_sha {
                return Err(OneError::Conflict(format!(
                    "{path} changed since it was read (non-fast-forward)"
                )));
            }
            let added = current.is_none();
            let blob = sha(r.head + 1, &format!("{path}{content}"));
            r.files.insert(path.to_owned(), (content.to_owned(), blob));
            let changes = if added {
                ChangedFiles {
                    added: vec![path.to_owned()],
                    ..ChangedFiles::default()
                }
            } else {
                ChangedFiles {
                    modified: vec![path.to_owned()],
                    ..ChangedFiles::default()
                }
            };
            Ok(r.commit(changes))
        })
    }

    async fn delete_file(
        &self,
        _token: &str,
        repo: &RepoRef,
        path: &str,
        _message: &str,
        _branch: &str,
        sha_: &str,
    ) -> Result<(), OneError> {
        self.with(|s| {
            let r = s
                .repos
                .get_mut(&key(repo))
                .ok_or_else(|| OneError::not_found(repo.full_name()))?;
            match r.files.get(path) {
                Some((_, current)) if current == sha_ => {
                    r.files.remove(path);
                    r.commit(ChangedFiles {
                        removed: vec![path.to_owned()],
                        ..ChangedFiles::default()
                    });
                    Ok(())
                }
                Some(_) => Err(OneError::Conflict(format!(
                    "{path} changed since it was read"
                ))),
                None => Err(OneError::not_found(path.to_owned())),
            }
        })
    }

    async fn readme(&self, _token: &str, repo: &RepoRef) -> Result<Option<String>, OneError> {
        Ok(self.with(|s| {
            s.repos
                .get(&key(repo))
                .and_then(|r| r.files.get("README.md").map(|(c, _)| c.clone()))
        }))
    }

    async fn watch_head(
        &self,
        _workspace: WorkspaceId,
        repo: &RepoRef,
        _branch: &str,
    ) -> Result<Option<String>, OneError> {
        Ok(self.with(|s| s.repos.get(&key(repo)).map(Repo::head_sha)))
    }

    async fn watch_list(
        &self,
        _workspace: WorkspaceId,
        repo: &RepoRef,
        dir: &str,
        _git_ref: &str,
    ) -> Result<Option<Vec<String>>, OneError> {
        let prefix = format!("{}/", dir.trim_end_matches('/'));
        Ok(Some(self.with(|s| {
            s.repos
                .get(&key(repo))
                .map(|r| {
                    r.files
                        .keys()
                        .filter_map(|p| p.strip_prefix(&prefix))
                        .filter(|rest| !rest.contains('/'))
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default()
        })))
    }

    async fn watch_file(
        &self,
        _workspace: WorkspaceId,
        repo: &RepoRef,
        path: &str,
        _git_ref: &str,
    ) -> Result<Option<String>, OneError> {
        Ok(self.with(|s| {
            s.repos
                .get(&key(repo))
                .and_then(|r| r.files.get(path).map(|(c, _)| c.clone()))
        }))
    }

    async fn watch_compare(
        &self,
        _workspace: WorkspaceId,
        repo: &RepoRef,
        base: &str,
        head: &str,
    ) -> Result<Option<ChangedFiles>, OneError> {
        Ok(self.with(|s| {
            if s.compare_down {
                return None;
            }
            let r = s.repos.get(&key(repo))?;
            r.find(base)?;
            r.find(head)?;
            let mut out = ChangedFiles::default();
            // Like a host's three-dot compare: `head` already in `base`'s history brings nothing.
            if base == head || r.range(head, base).is_some() {
                return Some(out);
            }
            let range = r.range(base, head)?;
            for c in range {
                out.added.extend(c.changes.added.iter().cloned());
                out.modified.extend(c.changes.modified.iter().cloned());
                out.removed.extend(c.changes.removed.iter().cloned());
            }
            Some(out)
        }))
    }

    // ── sources (spec 029 / H08) ────────────────────────────────────────────────────────

    /// A workspace App (decision 7) as the fake host makes them: the form goes to a page that
    /// does not exist (tests answer for the person), and codes starting `fake-app-code` convert.
    fn app_manifest(
        &self,
        request: &ever_one_vcs_api::AppManifestRequest,
    ) -> Result<Option<ever_one_vcs_api::AppManifestForm>, OneError> {
        let web_base = request
            .web_base
            .clone()
            .unwrap_or_else(|| "https://fake.example".into());
        Ok(Some(ever_one_vcs_api::AppManifestForm {
            post_url: format!("{web_base}/settings/apps/new?state={}", request.state),
            manifest: serde_json::json!({
                "name": request.name,
                "hook_attributes": { "url": request.hook_url },
                "redirect_url": request.redirect_url,
            }),
            api_base: format!("{web_base}/api"),
            web_base,
        }))
    }

    async fn convert_app_manifest(
        &self,
        _api_base: &str,
        code: &str,
    ) -> Result<ever_one_vcs_api::RegisteredApp, OneError> {
        let Some(n) = code.strip_prefix("fake-app-code") else {
            return Err(OneError::forbidden("the fake host refused the code"));
        };
        Ok(ever_one_vcs_api::RegisteredApp {
            app_id: format!("42{n}"),
            slug: format!("fake-app{n}"),
            name: format!("Fake App{n}"),
            owner: Some("fake-org".into()),
            html_url: None,
            client_id: format!("fake-client{n}"),
            client_secret: format!("fake-client-secret{n}"),
            webhook_secret: format!("fake-webhook-secret{n}"),
            private_key: "-----BEGIN PRIVATE KEY----- fake".into(),
        })
    }

    async fn verify_link(&self, account: AccountId, cx: &SourceCx) -> Result<LinkProof, OneError> {
        match &cx.credential {
            Credential::Installation { id } => {
                let listed = self.with(|s| {
                    s.installations
                        .get(&account.to_string())
                        .cloned()
                        .unwrap_or_else(|| vec![INSTALLATION.to_owned()])
                });
                if listed.iter().any(|i| i == id) {
                    Ok(LinkProof {
                        label: format!("{ORG} (installation {id})"),
                        // A workspace App's installations are named `<happ>:<id>` (decision 7).
                        external_ref: Some(
                            cx.app
                                .as_ref()
                                .map_or_else(|| id.clone(), |a| format!("{}:{id}", a.id)),
                        ),
                        login: Some(LOGIN.into()),
                        host_key: None,
                    })
                } else {
                    Err(OneError::forbidden(format!(
                        "installation {id} is not one your account can see on the host"
                    )))
                }
            }
            Credential::Token { .. } | Credential::Basic { .. } | Credential::SshKey { .. } => {
                Self::refuse_bad(cx)?;
                let visible = self.with(|s| s.repos.len() > s.revoked.len());
                if !visible {
                    return Err(OneError::forbidden(
                        "the token sees no repository on the host",
                    ));
                }
                Ok(LinkProof {
                    label: LOGIN.into(),
                    external_ref: None,
                    login: Some(LOGIN.into()),
                    host_key: None,
                })
            }
            Credential::None => Ok(LinkProof {
                label: "public repositories".into(),
                external_ref: None,
                login: None,
                host_key: None,
            }),
            Credential::OauthApp { .. } => Err(ever_one_vcs_api::unsupported(
                "fake",
                "verify_link (oauth_app)",
            )),
        }
    }

    async fn source_repos(
        &self,
        cx: &SourceCx,
        query: Option<&str>,
        page: u32,
    ) -> Result<Vec<SourceRepo>, OneError> {
        Self::refuse_bad(cx)?;
        let q = query.map(str::to_lowercase).unwrap_or_default();
        let anonymous = cx.credential == Credential::None;
        let mut all: Vec<SourceRepo> = self.with(|s| {
            s.repos
                .iter()
                .filter(|(_, r)| !s.revoked.contains(&r.id))
                .filter(|(_, r)| !(anonymous && r.private))
                .filter(|((_, n), _)| n.contains(&q))
                .map(|((o, n), r)| Self::source_repo(o, n, r))
                .collect()
        });
        all.sort_by(|a, b| b.external_id.cmp(&a.external_id));
        let page = usize::try_from(page.max(1) - 1).unwrap_or(0);
        Ok(all.into_iter().skip(page * 30).take(30).collect())
    }

    async fn repo_info(
        &self,
        cx: &SourceCx,
        repo: &RepoRef,
    ) -> Result<Option<SourceRepo>, OneError> {
        Self::refuse_bad(cx)?;
        let anonymous = cx.credential == Credential::None;
        let down = self.with(|s| {
            s.repos
                .get(&key(repo))
                .is_some_and(|r| s.unavailable.contains(&r.id))
        });
        if down && !anonymous {
            return Err(OneError::Upstream {
                service: "fake".into(),
                message: format!("the host did not answer for {}", repo.full_name()),
            });
        }
        Ok(self.with(|s| {
            s.repos
                .get(&key(repo))
                .filter(|r| !s.revoked.contains(&r.id))
                .filter(|r| !(anonymous && r.private))
                .map(|r| Self::source_repo(&repo.owner, &repo.repo, r))
        }))
    }

    async fn source_branches(
        &self,
        cx: &SourceCx,
        repo: &RepoRef,
    ) -> Result<Vec<RefInfo>, OneError> {
        Self::refuse_bad(cx)?;
        Ok(self
            .readable(cx, repo, |r| {
                r.branches
                    .iter()
                    .map(|(name, sha)| RefInfo {
                        name: name.clone(),
                        sha: sha.clone(),
                    })
                    .collect()
            })?
            .unwrap_or_default())
    }

    async fn tags(
        &self,
        cx: &SourceCx,
        repo: &RepoRef,
        page: u32,
    ) -> Result<Vec<RefInfo>, OneError> {
        Self::refuse_bad(cx)?;
        let all: Vec<RefInfo> = self
            .readable(cx, repo, |r| {
                r.tags
                    .iter()
                    .rev()
                    .map(|(name, sha)| RefInfo {
                        name: name.clone(),
                        sha: sha.clone(),
                    })
                    .collect()
            })?
            .unwrap_or_default();
        let page = usize::try_from(page.max(1) - 1).unwrap_or(0);
        Ok(all.into_iter().skip(page * 100).take(100).collect())
    }

    async fn resolve_ref(
        &self,
        cx: &SourceCx,
        repo: &RepoRef,
        git_ref: &str,
    ) -> Result<Option<String>, OneError> {
        Self::refuse_bad(cx)?;
        Ok(self.readable(cx, repo, |r| r.resolve(git_ref))?.flatten())
    }

    async fn list_tree(
        &self,
        cx: &SourceCx,
        repo: &RepoRef,
        git_ref: &str,
        path: &str,
        limit: usize,
    ) -> Result<Vec<TreeEntry>, OneError> {
        Self::refuse_bad(cx)?;
        self.count(repo, 1, 0, 0);
        Ok(self
            .readable(cx, repo, |r| {
                r.resolve(git_ref)
                    .and_then(|sha| r.find(&sha).map(|c| tree_entries(&c.tree, path, limit)))
                    .unwrap_or_default()
            })?
            .unwrap_or_default())
    }

    async fn read_blob(
        &self,
        cx: &SourceCx,
        repo: &RepoRef,
        git_ref: &str,
        path: &str,
        max_bytes: u64,
    ) -> Result<Option<Vec<u8>>, OneError> {
        Self::refuse_bad(cx)?;
        let content = self
            .readable(cx, repo, |r| {
                r.resolve(git_ref)
                    .and_then(|sha| r.find(&sha).and_then(|c| c.tree.get(path).cloned()))
            })?
            .flatten();
        match content {
            Some(c) if u64::try_from(c.len()).unwrap_or(u64::MAX) > max_bytes => {
                self.count(repo, 0, 1, 0);
                Err(ever_one_vcs_api::too_large(
                    u64::try_from(c.len()).ok(),
                    max_bytes,
                ))
            }
            other => {
                let bytes = other
                    .as_ref()
                    .map_or(0, |c| u64::try_from(c.len()).unwrap_or(u64::MAX));
                self.count(repo, 0, 1, bytes);
                Ok(other.map(String::into_bytes))
            }
        }
    }

    async fn commit(
        &self,
        cx: &SourceCx,
        repo: &RepoRef,
        sha_: &str,
    ) -> Result<Option<CommitInfo>, OneError> {
        Self::refuse_bad(cx)?;
        Ok(self
            .readable(cx, repo, |r| {
                r.find(sha_).map(|c| CommitInfo {
                    sha: c.sha.clone(),
                    message: c.message.clone(),
                    author_name: Some(LOGIN.into()),
                    authored_at: None,
                    url: Some(format!(
                        "https://fake.example/{}/{}/commit/{}",
                        repo.owner, repo.repo, c.sha
                    )),
                })
            })?
            .flatten())
    }

    async fn compare(
        &self,
        cx: &SourceCx,
        repo: &RepoRef,
        base: &str,
        head: &str,
    ) -> Result<Option<ChangedFiles>, OneError> {
        Self::refuse_bad(cx)?;
        if self.readable(cx, repo, |_| ())?.is_none() {
            return Ok(None);
        }
        self.watch_compare(cx.workspace, repo, base, head).await
    }

    async fn clone_credential(
        &self,
        cx: &SourceCx,
        repo: &RepoRef,
        ttl: time::Duration,
    ) -> Result<CloneCredential, OneError> {
        Self::refuse_bad(cx)?;
        let (owner, name) = self
            .readable(cx, repo, |_| (repo.owner.clone(), repo.repo.clone()))?
            .ok_or_else(|| OneError::not_found(repo.full_name()))?;
        let ttl = ttl.min(CLONE_TTL_MAX);
        let token = format!("fake-clone-{}", ulid::Ulid::new());
        let lease = Lease {
            connection: cx.connection.clone(),
            repository: format!("{owner}/{name}"),
            read_only: true,
            ttl_seconds: ttl.whole_seconds(),
            token_tail: token[token.len() - 8..].to_owned(),
        };
        self.with(|s| s.leases.push(lease));
        Ok(CloneCredential {
            url: format!("https://fake.example/{owner}/{name}.git"),
            repository: format!("{owner}/{name}"),
            read_only: true,
            auth: CloneAuth::Header {
                name: "Authorization".into(),
                value: format!("Bearer {token}"),
            },
            expires_at: Some(time::OffsetDateTime::now_utc() + ttl),
            narrowed: true,
            submodules: Vec::new(),
        })
    }

    /// The fake has one installation: a repository it holds rides on the clone credential, one
    /// it does not hold is outside it and refused by name (spec 029 / H08 decision 16).
    async fn clone_credential_with(
        &self,
        cx: &SourceCx,
        repo: &RepoRef,
        submodules: &[RepoRef],
        ttl: time::Duration,
    ) -> Result<CloneCredential, OneError> {
        let mut lease = self.clone_credential(cx, repo, ttl).await?;
        for sub in submodules {
            if self.readable(cx, sub, |_| ()).ok().flatten().is_none() {
                return Err(OneError::invalid(format!(
                    "submodule-outside-connection: `{}` is not in this installation",
                    sub.full_name()
                )));
            }
            lease.submodules.push(sub.full_name());
        }
        Ok(lease)
    }

    async fn pull_request(
        &self,
        cx: &SourceCx,
        repo: &RepoRef,
        number: u64,
    ) -> Result<Option<PullRequestInfo>, OneError> {
        Self::refuse_bad(cx)?;
        Ok(self
            .readable(cx, repo, |r| r.pulls.get(&number).cloned())?
            .flatten())
    }

    async fn create_branch(
        &self,
        cx: &SourceCx,
        repo: &RepoRef,
        name: &str,
        from_sha: &str,
    ) -> Result<(), OneError> {
        self.writable(cx, repo)?;
        self.with(|s| {
            let r = s
                .repos
                .get_mut(&key(repo))
                .ok_or_else(|| OneError::not_found(repo.full_name()))?;
            if r.find(from_sha).is_none() {
                return Err(OneError::not_found(format!("commit {from_sha}")));
            }
            if r.branches.contains_key(name) {
                return Err(OneError::Conflict(format!("branch {name} exists")));
            }
            r.branches.insert(name.to_owned(), from_sha.to_owned());
            Ok(())
        })
    }

    async fn commit_files(
        &self,
        cx: &SourceCx,
        repo: &RepoRef,
        branch: &str,
        parent_sha: &str,
        files: &[FileChange],
        message: &str,
    ) -> Result<String, OneError> {
        self.writable(cx, repo)?;
        self.with(|s| {
            let r = s
                .repos
                .get_mut(&key(repo))
                .ok_or_else(|| OneError::not_found(repo.full_name()))?;
            let head = r
                .branches
                .get(branch)
                .cloned()
                .ok_or_else(|| OneError::not_found(format!("branch {branch}")))?;
            if r.protected.contains(branch) {
                return Err(OneError::Conflict(format!(
                    "Protected branch update failed for {branch}"
                )));
            }
            if head != parent_sha {
                return Err(OneError::Conflict(format!(
                    "{branch} moved past {parent_sha} (not a fast-forward)"
                )));
            }
            let before = r.find(&head).map(|c| c.tree.clone()).unwrap_or_default();
            let mut tree = before.clone();
            for file in files {
                match &file.content {
                    Some(content) => {
                        tree.insert(file.path.clone(), content.clone());
                    }
                    None => {
                        tree.remove(&file.path);
                    }
                }
            }
            let changes = diff(&before, &tree);
            let sha = r.commit_on(branch, changes, message.to_owned(), tree);
            if branch == "main" {
                r.sync_files();
            }
            Ok(sha)
        })
    }

    async fn open_change_request(
        &self,
        cx: &SourceCx,
        repo: &RepoRef,
        head: &str,
        base: &str,
        title: &str,
        body: &str,
    ) -> Result<ChangeRequest, OneError> {
        self.writable(cx, repo)?;
        self.with(|s| {
            let r = s
                .repos
                .get_mut(&key(repo))
                .ok_or_else(|| OneError::not_found(repo.full_name()))?;
            let head_sha = r
                .branches
                .get(head)
                .cloned()
                .ok_or_else(|| OneError::not_found(format!("branch {head}")))?;
            if !r.branches.contains_key(base) {
                return Err(OneError::not_found(format!("branch {base}")));
            }
            if r.pulls
                .values()
                .any(|p| p.head_ref == head && p.state == "open")
            {
                return Err(OneError::Conflict(format!(
                    "a change request from {head} is already open"
                )));
            }
            let number = r.pulls.keys().max().copied().unwrap_or(0) + 1;
            r.pulls.insert(
                number,
                PullRequestInfo {
                    number,
                    title: title.to_owned(),
                    state: "open".into(),
                    head_sha,
                    head_ref: head.to_owned(),
                    head_repo: repo.full_name(),
                    base_ref: base.to_owned(),
                    from_fork: false,
                    author_login: LOGIN.into(),
                    draft: false,
                    labels: Vec::new(),
                },
            );
            r.bodies.insert(number, body.to_owned());
            Ok(ChangeRequest {
                number,
                url: format!(
                    "https://fake.example/{}/{}/pull/{number}",
                    repo.owner, repo.repo
                ),
            })
        })
    }

    async fn change_request(
        &self,
        cx: &SourceCx,
        repo: &RepoRef,
        number: u64,
    ) -> Result<Option<ChangeRequestState>, OneError> {
        Self::refuse_bad(cx)?;
        Ok(self
            .readable(cx, repo, |r| {
                r.pulls.get(&number).map(|p| ChangeRequestState {
                    state: p.state.clone(),
                    merge_sha: r.merged.get(&number).cloned(),
                })
            })?
            .flatten())
    }

    async fn merge_change_request(
        &self,
        cx: &SourceCx,
        repo: &RepoRef,
        number: u64,
    ) -> Result<String, OneError> {
        self.writable(cx, repo)?;
        Self::merge_change_request(self, repo, number)
    }

    async fn close_change_request(
        &self,
        cx: &SourceCx,
        repo: &RepoRef,
        number: u64,
        comment: &str,
    ) -> Result<(), OneError> {
        self.writable(cx, repo)?;
        self.with(|s| {
            let r = s
                .repos
                .get_mut(&key(repo))
                .ok_or_else(|| OneError::not_found(repo.full_name()))?;
            let pull = r
                .pulls
                .get_mut(&number)
                .ok_or_else(|| OneError::not_found(format!("change request #{number}")))?;
            if pull.state == "merged" {
                return Err(OneError::Conflict(format!(
                    "change request #{number} is merged"
                )));
            }
            pull.state = "closed".into();
            r.comments
                .entry(number)
                .or_default()
                .push(comment.to_owned());
            Ok(())
        })
    }

    async fn author_permission(
        &self,
        cx: &SourceCx,
        repo: &RepoRef,
        login: &str,
    ) -> Result<RepoPermission, OneError> {
        Self::refuse_bad(cx)?;
        self.readable(cx, repo, |_| ())?
            .ok_or_else(|| OneError::not_found(repo.full_name()))?;
        Ok(self.with(|s| {
            s.permission_calls += 1;
            s.permissions
                .get(login)
                .copied()
                .unwrap_or(if login == LOGIN {
                    RepoPermission::Admin
                } else {
                    RepoPermission::Read
                })
        }))
    }

    async fn set_commit_status(
        &self,
        cx: &SourceCx,
        repo: &RepoRef,
        sha: &str,
        status: &CommitStatus,
    ) -> Result<(), OneError> {
        self.writable(cx, repo)?;
        self.with(|s| {
            let r = s
                .repos
                .get_mut(&key(repo))
                .ok_or_else(|| OneError::not_found(repo.full_name()))?;
            if !r.commits.iter().any(|c| c.sha == sha) {
                return Err(OneError::not_found(format!("commit {sha}")));
            }
            r.statuses.push((sha.to_owned(), status.clone()));
            Ok(())
        })
    }

    async fn upsert_pr_comment(
        &self,
        cx: &SourceCx,
        repo: &RepoRef,
        number: u64,
        marker: &str,
        body: &str,
        known: Option<&str>,
    ) -> Result<String, OneError> {
        self.writable(cx, repo)?;
        let body = with_marker(marker, body);
        let known = known.and_then(|k| k.parse::<u64>().ok());
        self.with(|s| {
            let r = s
                .repos
                .get_mut(&key(repo))
                .ok_or_else(|| OneError::not_found(repo.full_name()))?;
            if !r.pulls.contains_key(&number) {
                return Err(OneError::not_found(format!("pull request #{number}")));
            }
            // The known ref first, else the newest comment carrying the marker.
            let found = known
                .filter(|k| r.notes.iter().any(|(id, n, _)| id == k && *n == number))
                .or_else(|| {
                    r.notes
                        .iter()
                        .rev()
                        .find(|(_, n, text)| {
                            *n == number && !marker.is_empty() && text.contains(marker)
                        })
                        .map(|(id, ..)| *id)
                });
            if let Some(id) = found {
                if let Some(note) = r.notes.iter_mut().find(|(at, ..)| *at == id) {
                    note.2 = body;
                }
                return Ok(id.to_string());
            }
            s.next_note += 1;
            let id = 7000 + s.next_note;
            r.notes.push((id, number, body));
            Ok(id.to_string())
        })
    }

    async fn report_deployment(
        &self,
        cx: &SourceCx,
        repo: &RepoRef,
        sha: &str,
        environment: &str,
        state: CommitState,
        url: Option<&str>,
    ) -> Result<(), OneError> {
        self.writable(cx, repo)?;
        self.with(|s| {
            let r = s
                .repos
                .get_mut(&key(repo))
                .ok_or_else(|| OneError::not_found(repo.full_name()))?;
            if !r.commits.iter().any(|c| c.sha == sha) {
                return Err(OneError::not_found(format!("commit {sha}")));
            }
            r.deployments.push((
                sha.to_owned(),
                environment.to_owned(),
                state,
                url.map(str::to_owned),
            ));
            Ok(())
        })
    }

    async fn ensure_webhook(
        &self,
        cx: &SourceCx,
        repo: &RepoRef,
        events: &[HookEvent],
    ) -> Result<HookRef, OneError> {
        Self::refuse_bad(cx)?;
        let id = self
            .readable(cx, repo, |r| r.id)?
            .ok_or_else(|| OneError::not_found(repo.full_name()))?;
        let n = self.with(|s| {
            if let Some(i) = s.hooks.iter().position(|(r, _)| *r == id) {
                s.hooks[i].1 = events.to_vec();
                i
            } else {
                s.hooks.push((id, events.to_vec()));
                s.hooks.len() - 1
            }
        });
        Ok(HookRef {
            external_id: format!("fake-hook-{n}"),
            url: "/v1/vcs-fake/push".into(),
        })
    }

    async fn add_deploy_key(
        &self,
        cx: &SourceCx,
        repo: &RepoRef,
        public_key: &str,
        read_only: bool,
    ) -> Result<KeyRef, OneError> {
        Self::refuse_bad(cx)?;
        let id = self
            .readable(cx, repo, |r| r.id)?
            .ok_or_else(|| OneError::not_found(repo.full_name()))?;
        let n = self.with(|s| {
            s.keys.push((id, public_key.to_owned(), read_only));
            s.keys.len()
        });
        Ok(KeyRef {
            external_id: Some(format!("fake-key-{n}")),
            fingerprint: format!("SHA256:{:032x}", fnv(public_key)),
        })
    }

    async fn remove_deploy_key(
        &self,
        cx: &SourceCx,
        repo: &RepoRef,
        key_: &KeyRef,
    ) -> Result<(), OneError> {
        Self::refuse_bad(cx)?;
        let id = self.readable(cx, repo, |r| r.id)?;
        self.with(|s| {
            s.keys.retain(|(r, public, _)| {
                Some(*r) != id || format!("SHA256:{:032x}", fnv(public)) != key_.fingerprint
            });
        });
        Ok(())
    }

    async fn refresh(&self, cx: &SourceCx) -> Result<Option<Credential>, OneError> {
        match &cx.credential {
            Credential::Token {
                refresh: Some(refresh),
                expires_at: Some(at),
                user,
                ..
            } if *at < time::OffsetDateTime::now_utc() + time::Duration::minutes(10) => {
                if refresh == BAD_TOKEN {
                    return Err(OneError::forbidden(
                        "the host refused the refresh token (reconnect)",
                    ));
                }
                Ok(Some(Credential::Token {
                    value: format!("fake-refreshed-{}", ulid::Ulid::new()),
                    refresh: Some(refresh.clone()),
                    expires_at: Some(time::OffsetDateTime::now_utc() + time::Duration::hours(8)),
                    user: user.clone(),
                }))
            }
            _ => Ok(None),
        }
    }

    fn searches_public(&self) -> bool {
        true
    }

    /// Public repositories whose name (or `owner/name`) contains `query`, an exact name first,
    /// then by name; 30 a page. Private and revoked repositories are never listed.
    async fn search_public(
        &self,
        _cx: &SourceCx,
        query: &str,
        page: u32,
    ) -> Result<Vec<SourceRepo>, OneError> {
        let q = query.trim().to_lowercase();
        if q.is_empty() {
            return Ok(Vec::new());
        }
        let mut found: Vec<(bool, String, SourceRepo)> = self.with(|s| {
            s.repos
                .iter()
                .filter(|(_, r)| !r.private && !s.revoked.contains(&r.id))
                .filter(|((o, n), _)| n.contains(&q) || format!("{o}/{n}").contains(&q))
                .map(|((o, n), r)| (*n != q, format!("{o}/{n}"), Self::source_repo(o, n, r)))
                .collect()
        });
        found.sort_by(|a, b| (a.0, &a.1).cmp(&(b.0, &b.1)));
        let page = usize::try_from(page.max(1) - 1).unwrap_or(0);
        Ok(found
            .into_iter()
            .skip(page * 30)
            .take(30)
            .map(|(_, _, repo)| repo)
            .collect())
    }
}

/// The plugin.
#[derive(Default)]
pub struct FakeVcsPlugin {
    fake: OnceLock<Option<Fake>>,
}

impl FakeVcsPlugin {
    /// A fresh plugin.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

#[async_trait]
impl Plugin for FakeVcsPlugin {
    fn manifest(&self) -> &'static PluginManifest {
        &MANIFEST
    }

    async fn init(&self, cx: &PluginContext) -> PluginResult<()> {
        let enabled = cx
            .config()
            .get("enabled")
            .and_then(Value::as_bool)
            .unwrap_or(false)
            || ever_one_plugin_api::env::var(&crate::MANIFEST, "ONE_VCS_FAKE")
                .is_ok_and(|v| v == "1");
        if !enabled {
            let _ = self.fake.set(None);
            return Ok(());
        }
        // Loopback installations only.
        ever_one_http_api::PublicUrl::loopback_only(cx.resources(), MANIFEST.id, "ONE_VCS_FAKE")?;
        let fake = Fake {
            state: shared_state(),
            pool: Some(cx.resources().require::<PgPool>(MANIFEST.id)?),
        };
        cx.resources()
            .require::<VcsProviders>(MANIFEST.id)?
            .register(Arc::new(fake.clone()));
        let _ = self.fake.set(Some(fake));
        Ok(())
    }

    fn register(&self, _registrar: &mut Registrar<'_>) -> PluginResult<Vec<Registration>> {
        Ok(Vec::new())
    }
}

impl HttpSurface for FakeVcsPlugin {
    fn plugin(&self) -> PluginId {
        MANIFEST.id
    }

    fn router(&self) -> Router {
        let Some(Some(fake)) = self.fake.get().cloned() else {
            return Router::new();
        };
        Router::new()
            .route("/push", post(push))
            .route("/repos", post(put_repo))
            .route("/tag", post(tag))
            .route("/pull", post(pull))
            .route("/permission", post(set_permission))
            .route("/redeliver", post(redeliver))
            .route("/forget", post(forget))
            .route("/rename", post(rename))
            .route("/revoke", post(revoke))
            .route("/unavailable", post(unavailable))
            .route("/faults", post(faults))
            .route("/installations", post(installations))
            .route("/leases", get(leases))
            .route("/calls", get(calls))
            .route("/file", get(file))
            .route("/grant", post(set_grant))
            .with_state(fake)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GrantBody {
    account: String,
    state: GrantState,
    /// Seconds until a `connected` token expires (default eight hours).
    expires_in: Option<i64>,
}

/// Sets what `account`'s token looks like (spec 009's failure cases).
async fn set_grant(
    State(fake): State<Fake>,
    Json(body): Json<GrantBody>,
) -> ApiResult<Json<Value>> {
    let account: AccountId = body
        .account
        .parse()
        .map_err(|_| ApiError::invalid("`account` is an account id"))?;
    fake.with(|s| {
        s.grants
            .insert(account.to_string(), (body.state, body.expires_in))
    });
    Ok(Json(serde_json::json!({ "account": account.to_string() })))
}

#[derive(Deserialize)]
struct ForgetBody {
    owner: String,
    repo: String,
}

/// Deletes a repository, as its owner would on the host (a pointer to it then dangles, R42).
async fn forget(State(fake): State<Fake>, Json(body): Json<ForgetBody>) -> Json<Value> {
    let repo_ref = RepoRef {
        host: "fake".into(),
        owner: body.owner,
        repo: body.repo,
    };
    let forgotten = fake.with(|s| s.repos.remove(&key(&repo_ref)).is_some());
    Json(serde_json::json!({ "forgotten": forgotten }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RenameBody {
    owner: String,
    repo: String,
    /// The new owner (a transfer); the same owner when absent.
    new_owner: Option<String>,
    new_repo: String,
}

/// Renames or transfers a repository: its id stays (decision 5).
async fn rename(State(fake): State<Fake>, Json(body): Json<RenameBody>) -> ApiResult<Json<Value>> {
    let from = (body.owner.to_lowercase(), body.repo.to_lowercase());
    let owner = body.new_owner.unwrap_or(body.owner);
    let to = (owner.to_lowercase(), body.new_repo.to_lowercase());
    let id = fake
        .with(|s| {
            if s.repos.contains_key(&to) {
                return Err(OneError::Conflict("the new name is taken".into()));
            }
            let repo = s
                .repos
                .remove(&from)
                .ok_or_else(|| OneError::not_found("repository"))?;
            let id = repo.id;
            s.repos.insert(to, repo);
            Ok(id)
        })
        .map_err(ApiError::from)?;
    Ok(Json(serde_json::json!({ "id": id.to_string() })))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RevokeBody {
    owner: String,
    repo: String,
    /// `false` gives access back.
    #[serde(default = "deliver_now")]
    revoked: bool,
}

/// Takes a repository away from every connection (an uninstalled app, a removed token scope).
async fn revoke(State(fake): State<Fake>, Json(body): Json<RevokeBody>) -> ApiResult<Json<Value>> {
    let k = (body.owner.to_lowercase(), body.repo.to_lowercase());
    fake.with(|s| {
        let id = s
            .repos
            .get(&k)
            .map(|r| r.id)
            .ok_or_else(|| OneError::not_found("repository"))?;
        if body.revoked {
            s.revoked.insert(id);
        } else {
            s.revoked.remove(&id);
        }
        Ok::<_, OneError>(())
    })
    .map_err(ApiError::from)?;
    Ok(Json(serde_json::json!({ "revoked": body.revoked })))
}

/// Makes the host answer connections about one repository with an outage (`unavailable: false`
/// ends it); anonymous reads still answer.
async fn unavailable(
    State(fake): State<Fake>,
    Json(body): Json<RevokeBody>,
) -> ApiResult<Json<Value>> {
    let k = (body.owner.to_lowercase(), body.repo.to_lowercase());
    fake.with(|s| {
        let id = s
            .repos
            .get(&k)
            .map(|r| r.id)
            .ok_or_else(|| OneError::not_found("repository"))?;
        if body.revoked {
            s.unavailable.insert(id);
        } else {
            s.unavailable.remove(&id);
        }
        Ok::<_, OneError>(())
    })
    .map_err(ApiError::from)?;
    Ok(Json(serde_json::json!({ "unavailable": body.revoked })))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FaultsBody {
    /// Compare answers "unavailable".
    #[serde(default)]
    compare_unavailable: bool,
}

/// Sets the host's faults.
async fn faults(State(fake): State<Fake>, Json(body): Json<FaultsBody>) -> Json<Value> {
    fake.with(|s| s.compare_down = body.compare_unavailable);
    Json(serde_json::json!({ "compare_unavailable": body.compare_unavailable }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct InstallationsBody {
    account: String,
    installations: Vec<String>,
}

/// Sets which app installations `account`'s token lists.
async fn installations(
    State(fake): State<Fake>,
    Json(body): Json<InstallationsBody>,
) -> ApiResult<Json<Value>> {
    let account: AccountId = body
        .account
        .parse()
        .map_err(|_| ApiError::invalid("`account` is an account id"))?;
    fake.with(|s| {
        s.installations
            .insert(account.to_string(), body.installations.clone())
    });
    Ok(Json(
        serde_json::json!({ "installations": body.installations }),
    ))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CallsQuery {
    owner: Option<String>,
    repo: Option<String>,
}

/// How often the host was asked for what (the caching checks), and, with `owner` and `repo`,
/// that repository's file API reads (spec 083 / H62's read budget).
async fn calls(State(fake): State<Fake>, Query(q): Query<CallsQuery>) -> Json<Value> {
    let mut out = serde_json::json!({ "author_permission": fake.with(|s| s.permission_calls) });
    if let (Some(owner), Some(repo)) = (q.owner, q.repo) {
        let reads = fake.reads(&RepoRef {
            host: "fake".into(),
            owner,
            repo,
        });
        out["reads"] = serde_json::json!(reads);
    }
    Json(out)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RepoBody {
    /// The owner (default the fake organisation).
    owner: Option<String>,
    name: String,
    /// path → content, committed on `main` in one commit.
    #[serde(default)]
    files: BTreeMap<String, String>,
    /// `public` or `private` (the default).
    #[serde(default = "private")]
    visibility: Visibility,
}

fn private() -> Visibility {
    Visibility::Private
}

/// Creates a repository with its files, public or private (spec 083 / H62).
async fn put_repo(
    State(fake): State<Fake>,
    Json(body): Json<RepoBody>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let owner = body.owner.unwrap_or_else(|| ORG.to_owned());
    let created = fake
        .put_repo(&owner, &body.name, &body.files, body.visibility)
        .map_err(ApiError::from)?;
    let head = fake.with(|s| s.repos.get(&key(&created)).map(Repo::head_sha));
    Ok((
        StatusCode::CREATED,
        Json(serde_json::json!({
            "repo": created.full_name(),
            "visibility": body.visibility,
            "head": head,
            "url": format!("https://fake.example/{}", created.full_name()),
        })),
    ))
}

/// The clone credentials minted, without their secrets.
async fn leases(State(fake): State<Fake>) -> Json<Vec<Lease>> {
    Json(fake.leases())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "each flag is one fault a test injects into the delivery"
)]
struct PushBody {
    owner: String,
    repo: String,
    /// path → new content, or `null` to delete.
    #[serde(default)]
    files: BTreeMap<String, Option<String>>,
    /// `false` commits without delivering the webhook yet (a late delivery comes with
    /// `/redeliver`).
    #[serde(default = "deliver_now")]
    deliver: bool,
    /// The branch (default `main`).
    branch: Option<String>,
    /// The head commit's message.
    #[serde(default)]
    message: String,
    /// The payload names no files and says its list is capped (a host's truncated payload).
    #[serde(default)]
    truncate: bool,
    /// The payload carries only `Push`'s own fields (a provider that sends no details).
    #[serde(default)]
    plain: bool,
    /// Deletes the branch instead of committing (the head becomes all zeros).
    #[serde(default)]
    delete: bool,
}

fn deliver_now() -> bool {
    true
}

async fn emit(fake: &Fake, kind: &str, data: Value) -> ApiResult<()> {
    let pool = fake
        .pool
        .as_ref()
        .ok_or_else(|| ApiError::from(OneError::NotConfigured("no database".into())))?;
    let mut tx = pool
        .begin()
        .await
        .map_err(|e| ApiError::from(OneError::from(DbError::sql(e))))?;
    OutboxWriter::append(&mut tx, &PendingEvent::new("vcs:fake", kind, data))
        .await
        .map_err(|e| ApiError::from(OneError::from(e)))?;
    tx.commit()
        .await
        .map_err(|e| ApiError::from(OneError::from(DbError::sql(e))))?;
    Ok(())
}

fn details(fake: &Fake, repo: &RepoRef, message: &str, truncated: bool) -> PushDetails {
    PushDetails {
        repo_id: fake.with(|s| s.repos.get(&key(repo)).map(|r| r.id.to_string())),
        head_message: Some(message.to_owned()),
        files_truncated: truncated,
    }
}

/// Commits changes (or deletes a branch) and emits `vcs.push` as a webhook would.
async fn push(State(fake): State<Fake>, Json(body): Json<PushBody>) -> ApiResult<Json<Value>> {
    let repo_ref = RepoRef {
        host: "fake".into(),
        owner: body.owner.clone(),
        repo: body.repo.clone(),
    };
    let branch = body.branch.clone().unwrap_or_else(|| "main".into());
    let (before, head, files) = if body.delete {
        let before = fake
            .with(|s| {
                let r = s.repos.get_mut(&key(&repo_ref))?;
                r.branches.remove(&branch)
            })
            .ok_or_else(|| ApiError::not_found("branch"))?;
        (before, "0".repeat(40), ChangedFiles::default())
    } else {
        fake.commit_to(&repo_ref, &branch, &body.files, &body.message)
            .map_err(ApiError::from)?
    };
    if !body.deliver {
        return Ok(Json(serde_json::json!({ "head": head })));
    }
    let event = Push {
        host: "fake".into(),
        installation: INSTALLATION.into(),
        owner: body.owner,
        repo: body.repo,
        git_ref: format!("refs/heads/{branch}"),
        // A new branch: the host sends zeros, as GitHub does.
        before: if is_zero_sha(&before) {
            "0".repeat(40)
        } else {
            before
        },
        head_sha: head.clone(),
        files: if body.truncate {
            ChangedFiles::default()
        } else {
            files
        },
        delivery: format!("fake-{head}-{}", ulid::Ulid::new()),
        workspace: None,
    };
    let data = if body.plain {
        serde_json::to_value(&event).map_err(|e| ApiError::from(OneError::internal(e)))?
    } else {
        push_payload(
            &event,
            &details(&fake, &repo_ref, &body.message, body.truncate),
        )
        .map_err(ApiError::from)?
    };
    emit(&fake, PUSH_EVENT, data).await?;
    Ok(Json(
        serde_json::json!({ "head": head, "before": event.before }),
    ))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TagBody {
    owner: String,
    repo: String,
    /// The tag's name.
    name: String,
    /// The commit (the head of `main` when absent).
    sha: Option<String>,
    /// `false` creates the tag without delivering the webhook.
    #[serde(default = "deliver_now")]
    deliver: bool,
}

/// Pushes a tag and emits `vcs.tag` (never `vcs.push`) as a webhook would.
async fn tag(State(fake): State<Fake>, Json(body): Json<TagBody>) -> ApiResult<Json<Value>> {
    let repo_ref = RepoRef {
        host: "fake".into(),
        owner: body.owner.clone(),
        repo: body.repo.clone(),
    };
    let at = fake
        .tag_at(&repo_ref, &body.name, body.sha.as_deref())
        .map_err(ApiError::from)?;
    if !body.deliver {
        return Ok(Json(serde_json::json!({ "sha": at })));
    }
    let message = fake
        .with(|s| {
            s.repos
                .get(&key(&repo_ref))
                .and_then(|r| r.find(&at).map(|c| c.message.clone()))
        })
        .unwrap_or_default();
    let event = Push {
        host: "fake".into(),
        installation: INSTALLATION.into(),
        owner: body.owner,
        repo: body.repo,
        git_ref: format!("refs/tags/{}", body.name),
        before: "0".repeat(40),
        head_sha: at.clone(),
        files: ChangedFiles::default(),
        delivery: format!("fake-tag-{}-{}", body.name, ulid::Ulid::new()),
        workspace: None,
    };
    let data = push_payload(&event, &details(&fake, &repo_ref, &message, false))
        .map_err(ApiError::from)?;
    emit(&fake, TAG_EVENT, data).await?;
    Ok(Json(serde_json::json!({ "sha": at })))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PullBody {
    owner: String,
    repo: String,
    number: u64,
    /// What happened.
    action: PullRequestAction,
    /// The head branch (its head is the pull request's head).
    head: String,
    /// The base branch (default `main`).
    base: Option<String>,
    /// The head is in another repository.
    #[serde(default)]
    from_fork: bool,
    /// The author (default the fake user).
    author: Option<String>,
    #[serde(default)]
    labels: Vec<String>,
    /// For `commented`: who wrote the comment and its whole body (a `/ever …` command).
    comment: Option<CommentBody>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CommentBody {
    login: String,
    body: String,
}

/// Emits a `/ever …` comment on an existing pull request as a host's comment delivery would: the
/// writer and the body, the head left out (the receiver reads it from the host).
async fn comment(fake: &Fake, body: PullBody) -> ApiResult<Json<Value>> {
    let repo_ref = RepoRef {
        host: "fake".into(),
        owner: body.owner.clone(),
        repo: body.repo.clone(),
    };
    let Some(said) = body.comment else {
        return Err(ApiError::from(OneError::invalid(
            "`commented` needs a comment",
        )));
    };
    let Some(comment) = ever_one_vcs_api::comment_command(&said.login, &said.body) else {
        return Ok(Json(
            serde_json::json!({ "ignored": "not a /ever command" }),
        ));
    };
    let (repo_id, author) = fake
        .with(|s| {
            let r = s.repos.get(&key(&repo_ref))?;
            let pull = r.pulls.get(&body.number)?;
            Some((r.id.to_string(), pull.author_login.clone()))
        })
        .ok_or_else(|| ApiError::not_found("repository or pull request"))?;
    let event = PullRequestEvent {
        host: "fake".into(),
        installation: INSTALLATION.into(),
        owner: body.owner,
        repo: body.repo,
        repo_external_id: Some(repo_id),
        number: body.number,
        action: PullRequestAction::Commented,
        head_sha: String::new(),
        head_ref: String::new(),
        head_repo: String::new(),
        base_ref: String::new(),
        from_fork: false,
        author_login: author,
        author_association: None,
        labels: body.labels,
        draft: false,
        comment: Some(comment),
        delivery: format!("fake-comment-{}", ulid::Ulid::new()),
        workspace: None,
    };
    emit(
        fake,
        PULL_REQUEST_EVENT,
        serde_json::to_value(&event).map_err(|e| ApiError::from(OneError::internal(e)))?,
    )
    .await?;
    Ok(Json(serde_json::json!({ "number": event.number })))
}

/// Opens or changes a pull request and emits `vcs.pull_request` as a webhook would; `commented`
/// emits a comment on an existing one.
async fn pull(State(fake): State<Fake>, Json(body): Json<PullBody>) -> ApiResult<Json<Value>> {
    if body.action == PullRequestAction::Commented {
        return comment(&fake, body).await;
    }
    let repo_ref = RepoRef {
        host: "fake".into(),
        owner: body.owner.clone(),
        repo: body.repo.clone(),
    };
    let base = body.base.clone().unwrap_or_else(|| "main".into());
    let author = body.author.clone().unwrap_or_else(|| LOGIN.into());
    let head_repo = if body.from_fork {
        format!("{author}/{}", body.repo)
    } else {
        repo_ref.full_name()
    };
    let (head_sha, repo_id) = fake
        .with(|s| {
            let r = s.repos.get_mut(&key(&repo_ref))?;
            let sha = r.branches.get(&body.head).cloned()?;
            let state = match body.action {
                PullRequestAction::Closed => "closed",
                PullRequestAction::Merged => "merged",
                _ => "open",
            };
            r.pulls.insert(
                body.number,
                PullRequestInfo {
                    number: body.number,
                    title: format!("pull request {}", body.number),
                    state: state.into(),
                    head_sha: sha.clone(),
                    head_ref: body.head.clone(),
                    head_repo: head_repo.clone(),
                    base_ref: base.clone(),
                    from_fork: body.from_fork,
                    author_login: author.clone(),
                    draft: false,
                    labels: body.labels.clone(),
                },
            );
            Some((sha, r.id.to_string()))
        })
        .ok_or_else(|| ApiError::not_found("repository or head branch"))?;
    let event = PullRequestEvent {
        host: "fake".into(),
        installation: INSTALLATION.into(),
        owner: body.owner,
        repo: body.repo,
        repo_external_id: Some(repo_id),
        number: body.number,
        action: body.action,
        head_sha: head_sha.clone(),
        head_ref: body.head,
        head_repo,
        base_ref: base,
        from_fork: body.from_fork,
        author_login: author,
        author_association: None,
        labels: body.labels,
        draft: false,
        comment: None,
        delivery: format!("fake-pr-{}", ulid::Ulid::new()),
        workspace: None,
    };
    emit(
        &fake,
        PULL_REQUEST_EVENT,
        serde_json::to_value(&event).map_err(|e| ApiError::from(OneError::internal(e)))?,
    )
    .await?;
    Ok(Json(serde_json::json!({ "head": head_sha })))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PermissionBody {
    login: String,
    permission: RepoPermission,
}

/// Sets what a login may do in every fake repository.
async fn set_permission(State(fake): State<Fake>, Json(body): Json<PermissionBody>) -> Json<Value> {
    fake.with(|s| s.permissions.insert(body.login.clone(), body.permission));
    Json(serde_json::json!({ "login": body.login }))
}

#[derive(Deserialize)]
struct RedeliverBody {
    owner: String,
    repo: String,
    sha: String,
}

/// Emits `vcs.push` again for a commit already made, as a host's late or retried delivery would.
async fn redeliver(
    State(fake): State<Fake>,
    Json(body): Json<RedeliverBody>,
) -> ApiResult<Json<Value>> {
    let repo_ref = RepoRef {
        host: "fake".into(),
        owner: body.owner.clone(),
        repo: body.repo.clone(),
    };
    let (before, files) = fake
        .with(|s| {
            let r = s.repos.get(&key(&repo_ref))?;
            let c = r.find(&body.sha)?;
            Some((c.parent.clone().unwrap_or_default(), c.changes.clone()))
        })
        .ok_or_else(|| ApiError::not_found("commit"))?;
    let event = Push {
        host: "fake".into(),
        installation: INSTALLATION.into(),
        owner: body.owner,
        repo: body.repo,
        git_ref: "refs/heads/main".into(),
        before,
        head_sha: body.sha.clone(),
        files,
        delivery: format!("fake-late-{}-{}", body.sha, ulid::Ulid::new()),
        workspace: None,
    };
    emit(
        &fake,
        PUSH_EVENT,
        serde_json::to_value(&event).map_err(|e| ApiError::from(OneError::internal(e)))?,
    )
    .await?;
    Ok(Json(serde_json::json!({ "sha": body.sha })))
}

#[derive(Deserialize)]
struct FileQuery {
    owner: String,
    repo: String,
    path: String,
}

async fn file(State(fake): State<Fake>, Query(q): Query<FileQuery>) -> Result<String, StatusCode> {
    fake.with(|s| {
        s.repos
            .get(&(q.owner.to_lowercase(), q.repo.to_lowercase()))
            .and_then(|r| r.files.get(&q.path).map(|(c, _)| c.clone()))
    })
    .ok_or(StatusCode::NOT_FOUND)
}

#[cfg(test)]
mod tests {
    use super::{Repo, sha};
    use ever_one_vcs_api::ChangedFiles;

    #[test]
    fn commits_get_distinct_shas() {
        let mut r = Repo::default();
        let a = r.commit(ChangedFiles::default());
        let b = r.commit(ChangedFiles::default());
        assert_ne!(a, b);
        assert_eq!(r.head_sha(), b);
        assert_eq!(sha(1, "x").len(), 40);
        assert_eq!(r.range(&a, &b).map(|c| c.len()), Some(1));
        assert!(r.range(&b, &a).is_none(), "b is not an ancestor of a");
    }

    ever_one_vcs_api::vcs_conformance!(async { Some(crate::scripted::FakeHost::new()) });
    ever_one_vcs_api::vcs_conformance_changes!(async { Some(crate::scripted::FakeHost::new()) });
    ever_one_vcs_api::vcs_conformance_feedback!(async { Some(crate::scripted::FakeHost::new()) });

    /// A file committed on `main` by hand is in a branch made from `main` afterwards, and in a
    /// commit on that branch (spec 028 / H07: a `GitOps` proposal keeps files it did not write).
    #[tokio::test]
    async fn a_branch_from_main_keeps_what_main_holds() {
        use std::collections::BTreeMap;

        use ever_one_vcs_api::conformance::ScriptedHost as _;
        use ever_one_vcs_api::{FileChange, VcsProvider as _};
        let host = crate::scripted::FakeHost::new();
        let fake = host.fake().clone();
        let repo = fake
            .create_with(
                "fake-org",
                &format!("keep-{}", ulid::Ulid::new()),
                &[("a.txt", "a")],
            )
            .unwrap();
        let mut by_hand = BTreeMap::new();
        by_hand.insert("dir/notes.md".to_owned(), Some("by hand".to_owned()));
        fake.commit_to(&repo, "main", &by_hand, "a note").unwrap();
        let cx = host.cx();
        let main = fake.resolve_ref(&cx, &repo, "main").await.unwrap().unwrap();
        fake.create_branch(&cx, &repo, "b", &main).await.unwrap();
        let files = [FileChange {
            path: "dir/x.yaml".into(),
            content: Some("x".into()),
        }];
        fake.commit_files(&cx, &repo, "b", &main, &files, "x")
            .await
            .unwrap();
        let on_b = fake.files_at(&repo, "b");
        assert_eq!(
            on_b.get("dir/notes.md").map(String::as_str),
            Some("by hand"),
            "{on_b:?}"
        );
        assert_eq!(on_b.get("dir/x.yaml").map(String::as_str), Some("x"));
    }

    /// Spec 083 / H62 (A-H62-2's control): public and private repositories, anonymous reads
    /// and the per-repository read counters.
    mod public {
        use std::collections::BTreeMap;

        use ever_one_core::WorkspaceId;
        use ever_one_vcs_api::{
            ANONYMOUS_CONNECTION, Credential, RepoRef, SourceCx, VcsProvider, Visibility,
        };

        use crate::{Fake, ORG, Reads};

        fn unique(prefix: &str) -> String {
            format!("{prefix}-{}", ulid::Ulid::new().to_string().to_lowercase())
        }

        fn files() -> BTreeMap<String, String> {
            BTreeMap::from([
                ("package.json".to_owned(), "{\"name\":\"site\"}".to_owned()),
                ("src/index.js".to_owned(), "console.log(1)".to_owned()),
            ])
        }

        fn anonymous() -> SourceCx {
            SourceCx::new(WorkspaceId::new(), ANONYMOUS_CONNECTION, Credential::None)
        }

        fn token() -> SourceCx {
            SourceCx::new(
                WorkspaceId::new(),
                "con_token",
                Credential::Token {
                    value: "a-token".into(),
                    refresh: None,
                    expires_at: None,
                    user: None,
                },
            )
        }

        #[tokio::test]
        async fn a_private_repository_is_invisible_anonymously_and_visible_through_a_token() {
            let fake = Fake::detached();
            let repo = fake
                .put_repo(ORG, &unique("private"), &files(), Visibility::Private)
                .unwrap();
            let anon = anonymous();
            assert!(fake.repo_info(&anon, &repo).await.unwrap().is_none());
            assert!(
                fake.resolve_ref(&anon, &repo, "main")
                    .await
                    .unwrap()
                    .is_none()
            );
            assert!(
                fake.list_tree(&anon, &repo, "main", "", 100)
                    .await
                    .unwrap()
                    .is_empty()
            );
            assert!(
                fake.read_blob(&anon, &repo, "main", "package.json", 1_000)
                    .await
                    .unwrap()
                    .is_none()
            );
            assert!(
                fake.source_branches(&anon, &repo).await.unwrap().is_empty(),
                "no branch of it either"
            );
            // The control: a token connection sees and reads it.
            let tok = token();
            let info = fake.repo_info(&tok, &repo).await.unwrap().unwrap();
            assert!(info.private);
            let head = fake
                .resolve_ref(&tok, &repo, "main")
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                fake.list_tree(&tok, &repo, &head, "", 100)
                    .await
                    .unwrap()
                    .len(),
                3,
                "two files and the src directory"
            );
            assert_eq!(
                fake.read_blob(&tok, &repo, &head, "package.json", 1_000)
                    .await
                    .unwrap()
                    .unwrap(),
                b"{\"name\":\"site\"}"
            );
            // Made public, anyone reads it.
            fake.set_private(&repo, false).unwrap();
            assert!(!fake.repo_info(&anon, &repo).await.unwrap().unwrap().private);
            assert!(
                fake.read_blob(&anon, &repo, "main", "src/index.js", 1_000)
                    .await
                    .unwrap()
                    .is_some()
            );
            // Every file API read was counted, refused or not: 2 trees, 3 blobs (the bytes are
            // those answered: 15 + 14).
            assert_eq!(
                fake.reads(&repo),
                Reads {
                    tree: 2,
                    blob: 3,
                    bytes: 15 + 14
                }
            );
        }

        #[tokio::test]
        async fn a_search_lists_public_repositories_only() {
            let fake = Fake::detached();
            let stem = unique("searchable");
            let public = fake
                .put_repo(ORG, &format!("{stem}-a"), &files(), Visibility::Public)
                .unwrap();
            let private = fake
                .put_repo(ORG, &format!("{stem}-b"), &files(), Visibility::Private)
                .unwrap();
            let names = |found: Vec<ever_one_vcs_api::SourceRepo>| -> Vec<String> {
                found.into_iter().map(|r| r.name).collect()
            };
            let found = names(fake.search_public(&anonymous(), &stem, 1).await.unwrap());
            assert_eq!(found, std::slice::from_ref(&public.repo));
            // The control: once public, the other one is listed too.
            fake.set_private(&private, false).unwrap();
            let found = names(fake.search_public(&anonymous(), &stem, 1).await.unwrap());
            assert_eq!(found, [public.repo, private.repo]);
            assert!(
                fake.search_public(&anonymous(), "  ", 1)
                    .await
                    .unwrap()
                    .is_empty()
            );
        }

        #[test]
        fn bad_paths_are_refused_and_addresses_parse() {
            let fake = Fake::detached();
            for bad in ["", "/etc/passwd", "a/../b", "a//b", "a\\b"] {
                let files = BTreeMap::from([(bad.to_owned(), "x".to_owned())]);
                assert!(
                    fake.put_repo(ORG, &unique("bad"), &files, Visibility::Public)
                        .is_err(),
                    "{bad:?}"
                );
            }
            assert_eq!(
                fake.parse_url("https://fake.example/acme/site.git"),
                Some(RepoRef {
                    host: "fake".into(),
                    owner: "acme".into(),
                    repo: "site".into()
                })
            );
            assert_eq!(
                fake.parse_url("https://fake.example/acme/site/tree/main"),
                None
            );
            assert_eq!(fake.parse_url("https://github.com/acme/site"), None);
        }

        /// Spec 083 / H62: every repository of the deploy flow's fixture corpus loads into
        /// the fake and reads back whole through the file API.
        #[tokio::test]
        async fn the_deploy_flow_fixtures_load_and_read_back() {
            let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../deploy-flow/fixtures/repos");
            let fake = Fake::detached();
            let tok = token();
            let mut loaded = 0;
            for entry in std::fs::read_dir(&root).unwrap() {
                let dir = entry.unwrap().path();
                if dir.file_name().is_some_and(|n| n == "hostile") {
                    // Bytes that are not UTF-8: the fake host holds text, and refuses them.
                    assert!(crate::scripted::load_fixture(&dir).is_err());
                    continue;
                }
                let files = crate::scripted::load_fixture(&dir).unwrap();
                let name = unique(&dir.file_name().unwrap().to_string_lossy());
                let repo = fake
                    .put_repo(ORG, &name, &files, Visibility::Private)
                    .unwrap();
                let head = fake
                    .resolve_ref(&tok, &repo, "main")
                    .await
                    .unwrap()
                    .unwrap();
                let listed = fake
                    .list_tree(&tok, &repo, &head, "", 20_000)
                    .await
                    .unwrap();
                let listed_files = listed
                    .iter()
                    .filter(|e| e.kind == ever_one_vcs_api::TreeKind::File)
                    .count();
                assert_eq!(listed_files, files.len(), "{name}");
                for (path, content) in &files {
                    let read = fake
                        .read_blob(&tok, &repo, &head, path, 1 << 20)
                        .await
                        .unwrap()
                        .unwrap();
                    assert_eq!(read, content.as_bytes(), "{name}/{path}");
                }
                loaded += 1;
            }
            assert_eq!(loaded, 14, "the fourteen repositories of plan §11");
        }

        /// Review fix: a symbolic link in a fixture is skipped, never followed (the regular file
        /// beside it is the control).
        #[cfg(unix)]
        #[test]
        fn a_fixture_symlink_is_never_followed() {
            let dir = std::env::temp_dir().join(unique("vcs-fake-symlink"));
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("package.json"), "{}").unwrap();
            std::os::unix::fs::symlink("/etc/hostname", dir.join("leak.txt")).unwrap();
            let files = crate::scripted::load_fixture(&dir).unwrap();
            assert_eq!(files.keys().collect::<Vec<_>>(), ["package.json"]);
            std::fs::remove_dir_all(&dir).unwrap();
        }

        #[test]
        fn a_fixture_directory_loads_with_relative_paths() {
            let dir = std::env::temp_dir().join(unique("vcs-fake-fixture"));
            std::fs::create_dir_all(dir.join("src/lib")).unwrap();
            std::fs::write(dir.join("package.json"), "{}").unwrap();
            std::fs::write(dir.join("src/lib/a.js"), "a").unwrap();
            let files = crate::scripted::load_fixture(&dir).unwrap();
            assert_eq!(
                files.keys().collect::<Vec<_>>(),
                ["package.json", "src/lib/a.js"]
            );
            std::fs::write(dir.join("binary.bin"), [0xff, 0xfe, 0x00]).unwrap();
            assert!(crate::scripted::load_fixture(&dir).is_err(), "not text");
            std::fs::remove_dir_all(&dir).unwrap();
            assert!(crate::scripted::load_fixture(&dir).is_err(), "gone");
        }
    }

    /// Known-good controls for the kit: a provider that mints wide clone credentials, or forgets a
    /// tag, fails the scenarios that look for it.
    mod controls {
        use std::sync::Arc;

        use async_trait::async_trait;
        use ever_one_core::{AccountId, OneError, WorkspaceId};
        use ever_one_vcs_api::conformance::{
            ScriptedHost, clone_credentials_are_narrow, resolves_refs,
        };
        use ever_one_vcs_api::{
            ChangedFiles, CloneCredential, FileAt, HostAccount, Owner, RepoRef, RepoSummary,
            SourceCx, VcsProvider,
        };

        use crate::Fake;
        use crate::scripted::FakeHost;

        /// The fake, with one behaviour broken.
        struct Broken {
            fake: Fake,
            wide_clones: bool,
        }

        #[async_trait]
        #[allow(
            clippy::many_single_char_names,
            reason = "a pass-through of every method to the fake"
        )]
        impl VcsProvider for Broken {
            fn id(&self) -> &'static str {
                "broken"
            }
            fn label(&self) -> &'static str {
                "Broken"
            }
            async fn user_token(&self, a: AccountId) -> Result<Option<String>, OneError> {
                self.fake.user_token(a).await
            }
            async fn whoami(&self, t: &str) -> Result<HostAccount, OneError> {
                self.fake.whoami(t).await
            }
            async fn owners(&self, t: &str) -> Result<Vec<Owner>, OneError> {
                self.fake.owners(t).await
            }
            async fn repos(&self, t: &str, o: &str) -> Result<Vec<RepoSummary>, OneError> {
                self.fake.repos(t, o).await
            }
            async fn repo(&self, t: &str, r: &RepoRef) -> Result<Option<RepoSummary>, OneError> {
                self.fake.repo(t, r).await
            }
            async fn branches(&self, t: &str, r: &RepoRef) -> Result<Vec<String>, OneError> {
                self.fake.branches(t, r).await
            }
            async fn create_repo(
                &self,
                t: &str,
                o: &str,
                n: &str,
                p: bool,
            ) -> Result<RepoSummary, OneError> {
                self.fake.create_repo(t, o, n, p).await
            }
            async fn read_file(
                &self,
                t: &str,
                r: &RepoRef,
                p: &str,
                g: &str,
            ) -> Result<Option<FileAt>, OneError> {
                self.fake.read_file(t, r, p, g).await
            }
            async fn write_file(
                &self,
                t: &str,
                r: &RepoRef,
                p: &str,
                c: &str,
                m: &str,
                b: &str,
                s: Option<&str>,
            ) -> Result<String, OneError> {
                self.fake.write_file(t, r, p, c, m, b, s).await
            }
            async fn delete_file(
                &self,
                t: &str,
                r: &RepoRef,
                p: &str,
                m: &str,
                b: &str,
                s: &str,
            ) -> Result<(), OneError> {
                self.fake.delete_file(t, r, p, m, b, s).await
            }
            async fn readme(&self, t: &str, r: &RepoRef) -> Result<Option<String>, OneError> {
                self.fake.readme(t, r).await
            }
            async fn watch_head(
                &self,
                w: WorkspaceId,
                r: &RepoRef,
                b: &str,
            ) -> Result<Option<String>, OneError> {
                self.fake.watch_head(w, r, b).await
            }
            async fn watch_compare(
                &self,
                w: WorkspaceId,
                r: &RepoRef,
                a: &str,
                b: &str,
            ) -> Result<Option<ChangedFiles>, OneError> {
                self.fake.watch_compare(w, r, a, b).await
            }
            async fn resolve_ref(
                &self,
                cx: &SourceCx,
                r: &RepoRef,
                g: &str,
            ) -> Result<Option<String>, OneError> {
                if g.starts_with("refs/tags/") {
                    return Ok(None);
                }
                self.fake.resolve_ref(cx, r, g).await
            }
            async fn clone_credential(
                &self,
                cx: &SourceCx,
                r: &RepoRef,
                ttl: time::Duration,
            ) -> Result<CloneCredential, OneError> {
                let mut lease = self.fake.clone_credential(cx, r, ttl).await?;
                if self.wide_clones {
                    lease.repository = format!("{}/*", r.owner);
                    lease.expires_at = Some(time::OffsetDateTime::now_utc() + ttl);
                }
                Ok(lease)
            }
        }

        struct BrokenHost {
            inner: FakeHost,
            wide_clones: bool,
        }

        #[async_trait]
        impl ScriptedHost for BrokenHost {
            fn provider(&self) -> Arc<dyn VcsProvider> {
                Arc::new(Broken {
                    fake: self.inner.fake().clone(),
                    wide_clones: self.wide_clones,
                })
            }
            fn cx(&self) -> SourceCx {
                self.inner.cx()
            }
            async fn create_repo(&self, n: &str, f: &[(&str, &str)]) -> Result<RepoRef, String> {
                self.inner.create_repo(n, f).await
            }
            async fn commit(
                &self,
                r: &RepoRef,
                b: &str,
                c: &[(&str, Option<&str>)],
                m: &str,
            ) -> Result<String, String> {
                self.inner.commit(r, b, c, m).await
            }
            async fn tag(&self, r: &RepoRef, n: &str, s: &str) -> Result<(), String> {
                self.inner.tag(r, n, s).await
            }
        }

        #[tokio::test]
        async fn the_kit_fails_a_provider_that_breaks_the_contract() {
            let wide = BrokenHost {
                inner: FakeHost::new(),
                wide_clones: true,
            };
            let why = clone_credentials_are_narrow(&wide).await.unwrap_err();
            assert!(why.contains("scope"), "{why}");
            // The tags this provider forgets fail ref resolution; its clones pass (control).
            let tagless = BrokenHost {
                inner: FakeHost::new(),
                wide_clones: false,
            };
            assert!(resolves_refs(&tagless).await.unwrap_err().contains("tag"));
            clone_credentials_are_narrow(&tagless).await.unwrap();
        }
    }
}
