//! `ever-one-vcs-api` — the contract every Git host implements (`vcs-github` first; `vcs-gitlab`;
//! `vcs-fake` for tests).
//!
//! Two planes, two credentials (rule R56):
//! - **as the person** — creating repos and committing registry files use the person's own
//!   user-to-server token, which the provider plugin stores sealed and refreshes itself
//!   ([`VcsProvider::user_token`]); callers never see where it lives.
//! - **as the watch** — reading HEAD and diffs for the reconciler uses the provider's own
//!   least-privilege app credential (contents: read).
//!
//! Push and installation webhooks never reach other plugins directly: the provider verifies them
//! and appends [`PUSH_EVENT`] / [`INSTALLATION_EVENT`] to the outbox, and whoever cares
//! (`projects`) consumes them durably.
//!
//! A provider that serves workspace connections only (a generic Git server, Gitea, Bitbucket)
//! implements neither of those planes: their methods default to "nobody is connected", "the
//! watch sees nothing" and [`source::unsupported`].
//!
//! A third plane (spec 029 / H08, [`source`]): **as a workspace connection**. The `sources`
//! plugin owns connections and their sealed credentials and passes one per call in a
//! [`source::SourceCx`]; the methods that take one all have default bodies answering
//! [`source::unsupported`], so a provider grows into them one by one. Tags, pull requests and
//! published packages are events of their own ([`source::TAG_EVENT`],
//! [`source::PULL_REQUEST_EVENT`], [`source::PACKAGE_EVENT`]). [`conformance`] is the scenario kit
//! every provider runs; [`slots`] are how builds and deployments reach a resource's source, and
//! how the deploy flow (spec 083 / H62) reads a repository before any resource exists
//! ([`RepoReader`]: through a workspace connection, or anonymously for a public repository).

#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        reason = "assertions in tests are the point"
    )
)]

pub mod conformance;
pub mod overlay;
pub mod slots;
pub mod source;

use std::sync::{Arc, PoisonError, RwLock};

use async_trait::async_trait;
use ever_one_core::{AccountId, OneError, WorkspaceId};
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;

pub use overlay::{Overlay, OverlayOp, ResolvedOverlay};
pub use slots::{
    ANONYMOUS_CONNECTION, BuildSource, CheckoutProvider, CheckoutSpec, HeadResolver, HookRegistry,
    InlineFile, InlineSource, InstalledHook, LocatedRepo, ReadCx, RepoLocator, RepoReadProvider,
    RepoReader, RepoWriteProvider, RepoWriter, ResolvedCommit, SourceCheckout, SourceHooks,
    SourceResolver, Submodules, UploadSource, Visibility, WriteCx,
};
pub use source::{
    AppKey, AppManifestForm, AppManifestRequest, ChangeRequest, ChangeRequestState, CloneAuth,
    CloneCredential, CommitInfo, CommitState, CommitStatus, Credential, FileChange, HookEvent,
    HookRef, HookSpec, HostKey, KeyRef, LinkProof, OauthGrant, PACKAGE_EVENT, PULL_REQUEST_EVENT,
    PackagePublished, PullRequestAction, PullRequestComment, PullRequestEvent, PullRequestInfo,
    PushDetails, RefInfo, RegisteredApp, RepoCredential, RepoPermission, SourceCx, SourceRepo,
    TAG_EVENT, TreeEntry, TreeKind, comment_command, ever_command, is_too_large, too_large,
    unsupported, with_marker,
};

/// Outbox event: a verified push to a watched repo. Payload is [`Push`].
pub const PUSH_EVENT: &str = "vcs.push";
/// Outbox event: an app installation changed. Payload is [`InstallationChange`].
pub const INSTALLATION_EVENT: &str = "vcs.installation";

/// A repository address.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct RepoRef {
    /// Provider id (`github`).
    pub host: String,
    /// Owner login (user or organisation).
    pub owner: String,
    /// Repository name.
    pub repo: String,
}

impl RepoRef {
    /// `owner/repo`.
    #[must_use]
    pub fn full_name(&self) -> String {
        format!("{}/{}", self.owner, self.repo)
    }
}

/// A repository as listed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoSummary {
    /// Owner login.
    pub owner: String,
    /// Name.
    pub name: String,
    /// Private?
    pub private: bool,
    /// Default branch.
    pub default_branch: String,
    /// Browser URL.
    pub html_url: String,
}

/// Someone a repo can be created under.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Owner {
    /// Login.
    pub login: String,
    /// `user` or `organization`.
    pub kind: String,
}

/// The person's account on the host.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostAccount {
    /// Stable host user id.
    pub id: String,
    /// Login / handle.
    pub login: String,
    /// Avatar.
    pub avatar_url: Option<String>,
}

/// The person's own user-to-server token and what is known about it (spec 009 decision 8).
/// `Debug` never prints the token.
#[derive(Clone, PartialEq, Eq)]
pub struct UserGrant {
    /// The access token. A secret: it goes to the person's own `0`, nowhere else.
    pub token: String,
    /// The host login the token belongs to, when known.
    pub login: Option<String>,
    /// When it stops working; `None` for a token that never expires.
    pub expires_at: Option<OffsetDateTime>,
}

impl std::fmt::Debug for UserGrant {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UserGrant")
            .field("token", &"<redacted>")
            .field("login", &self.login)
            .field("expires_at", &self.expires_at)
            .finish()
    }
}

/// What storage knows about a person's connection to a host, without a network call or
/// unsealing anything: enough to tell whether [`VcsProvider::user_grant`] can be expected to
/// answer (spec 009, `whoami`'s `github.connected`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UserLink {
    /// The host login.
    pub login: String,
    /// When the stored token stops working; `None` for one that never expires.
    pub expires_at: Option<OffsetDateTime>,
    /// A refresh token is stored, not known to have expired, to renew it.
    pub renewable: bool,
}

impl UserLink {
    /// Whether a token good until `until` can be had: one that is, or one a refresh can renew. A
    /// token that never expires counts only when `non_expiring_ok`.
    #[must_use]
    pub fn usable(&self, until: OffsetDateTime, non_expiring_ok: bool) -> bool {
        self.expires_at
            .map_or(non_expiring_ok, |at| at > until || self.renewable)
    }
}

/// A file read at a ref.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileAt {
    /// UTF-8 content.
    pub content: String,
    /// The blob sha (the optimistic-concurrency token for the next write).
    pub sha: String,
}

/// The paths a range of commits touched.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChangedFiles {
    /// Added paths.
    pub added: Vec<String>,
    /// Modified paths.
    pub modified: Vec<String>,
    /// Removed paths.
    pub removed: Vec<String>,
}

impl ChangedFiles {
    /// Whether nothing changed.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.added.is_empty() && self.modified.is_empty() && self.removed.is_empty()
    }
}

/// A verified push ([`PUSH_EVENT`] payload).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Push {
    /// Provider id.
    pub host: String,
    /// The app installation that delivered it (string: hosts differ).
    pub installation: String,
    /// Owner.
    pub owner: String,
    /// Repo.
    pub repo: String,
    /// `refs/heads/main`.
    #[serde(rename = "ref")]
    pub git_ref: String,
    /// Commit before the push (may be all zeros for a new branch).
    pub before: String,
    /// Head commit after the push.
    pub head_sha: String,
    /// Paths touched across the pushed commits.
    pub files: ChangedFiles,
    /// The host's delivery id (dedupe / audit).
    pub delivery: String,
    /// The team whose watch delivered it, for hosts that watch per team (a GitLab hook belongs to
    /// one team); `None` for an app installation that serves every team watching the repo.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<WorkspaceId>,
}

/// An installation change ([`INSTALLATION_EVENT`] payload).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstallationChange {
    /// Provider id.
    pub host: String,
    /// Installation id.
    pub installation: String,
    /// `created`, `deleted`, `suspend`, `unsuspend`, `added`, `removed`.
    pub action: String,
    /// Repositories the change names (`owner`, `repo`).
    pub repos: Vec<(String, String)>,
}

/// A Git host.
#[async_trait]
pub trait VcsProvider: Send + Sync {
    /// Stable id (`github`).
    fn id(&self) -> &str;

    /// Human label.
    fn label(&self) -> &str;

    /// The person's current access token, refreshed if needed; `None` when they have not
    /// connected this host. By default nobody has: a host that serves workspace connections only
    /// (spec 029 / H08) keeps no personal links.
    ///
    /// # Errors
    /// Storage or refresh failures.
    async fn user_token(&self, _account: AccountId) -> Result<Option<String>, OneError> {
        Ok(None)
    }

    /// The person's token, valid for at least `min_valid` (refreshed if less remains), with its
    /// login and expiry; `None` when they have not connected this host, or the connection lapsed
    /// with nothing to refresh it. A host that does not know expiry answers `expires_at: None`.
    ///
    /// # Errors
    /// [`OneError::Forbidden`] when the host refused the stored credential (reconnect);
    /// [`OneError::Upstream`] when the host is unreachable; storage failures.
    async fn user_grant(
        &self,
        account: AccountId,
        min_valid: time::Duration,
    ) -> Result<Option<UserGrant>, OneError> {
        let _ = min_valid;
        Ok(self.user_token(account).await?.map(|token| UserGrant {
            token,
            login: None,
            expires_at: None,
        }))
    }

    /// The person's connection as stored: no network call, nothing unsealed. `None` when not
    /// connected (or unknown to this host).
    ///
    /// # Errors
    /// Storage failures.
    async fn user_link(&self, _account: AccountId) -> Result<Option<UserLink>, OneError> {
        Ok(None)
    }

    /// Who the token belongs to.
    ///
    /// # Errors
    /// [`OneError::Upstream`] / [`OneError::Forbidden`] for a revoked token.
    async fn whoami(&self, _token: &str) -> Result<HostAccount, OneError> {
        Err(unsupported(self.id(), "whoami"))
    }

    /// Owners the person can create repos under (themselves first, then organisations).
    ///
    /// # Errors
    /// Host failures.
    async fn owners(&self, _token: &str) -> Result<Vec<Owner>, OneError> {
        Err(unsupported(self.id(), "owners"))
    }

    /// Repos of an owner the person can see (most recently pushed first).
    ///
    /// # Errors
    /// Host failures.
    async fn repos(&self, _token: &str, _owner: &str) -> Result<Vec<RepoSummary>, OneError> {
        Err(unsupported(self.id(), "repos"))
    }

    /// One repo, `None` when absent or invisible to the person.
    ///
    /// # Errors
    /// Host failures.
    async fn repo(&self, _token: &str, _repo: &RepoRef) -> Result<Option<RepoSummary>, OneError> {
        Err(unsupported(self.id(), "repo"))
    }

    /// Branch names.
    ///
    /// # Errors
    /// Host failures.
    async fn branches(&self, _token: &str, _repo: &RepoRef) -> Result<Vec<String>, OneError> {
        Err(unsupported(self.id(), "branches"))
    }

    /// Creates a repo (initialised with a README so it has a default branch).
    ///
    /// # Errors
    /// [`OneError::Conflict`] when the name is taken; host failures.
    async fn create_repo(
        &self,
        _token: &str,
        _owner: &str,
        _name: &str,
        _private: bool,
    ) -> Result<RepoSummary, OneError> {
        Err(unsupported(self.id(), "create_repo"))
    }

    /// Reads a file at `git_ref`, `None` when absent.
    ///
    /// # Errors
    /// Host failures.
    async fn read_file(
        &self,
        _token: &str,
        _repo: &RepoRef,
        _path: &str,
        _git_ref: &str,
    ) -> Result<Option<FileAt>, OneError> {
        Err(unsupported(self.id(), "read_file"))
    }

    /// Creates or updates one file as one commit. `prior_sha` is the blob sha the caller read
    /// (`None` to create); a stale one is [`OneError::Conflict`] — never an overwrite (R43).
    /// Returns the commit sha.
    ///
    /// # Errors
    /// [`OneError::Conflict`], host failures.
    #[allow(
        clippy::too_many_arguments,
        reason = "mirrors the host's contents API one-to-one"
    )]
    async fn write_file(
        &self,
        _token: &str,
        _repo: &RepoRef,
        _path: &str,
        _content: &str,
        _message: &str,
        _branch: &str,
        _prior_sha: Option<&str>,
    ) -> Result<String, OneError> {
        Err(unsupported(self.id(), "write_file"))
    }

    /// Deletes one file as one commit.
    ///
    /// # Errors
    /// [`OneError::Conflict`] for a stale sha, host failures.
    async fn delete_file(
        &self,
        _token: &str,
        _repo: &RepoRef,
        _path: &str,
        _message: &str,
        _branch: &str,
        _sha: &str,
    ) -> Result<(), OneError> {
        Err(unsupported(self.id(), "delete_file"))
    }

    /// The README text, `None` when there is none.
    ///
    /// # Errors
    /// Host failures.
    async fn readme(&self, _token: &str, _repo: &RepoRef) -> Result<Option<String>, OneError> {
        Err(unsupported(self.id(), "readme"))
    }

    /// HEAD of `branch`, read with `workspace`'s watch credential for the repo; `None` when the
    /// watch cannot see it. A host that watches per team never reads one team's repo with another
    /// team's credential.
    ///
    /// # Errors
    /// Host failures.
    async fn watch_head(
        &self,
        _workspace: WorkspaceId,
        _repo: &RepoRef,
        _branch: &str,
    ) -> Result<Option<String>, OneError> {
        Ok(None)
    }

    /// Paths changed between two commits, read with the watch credential; `None` when the
    /// comparison is unavailable (the caller then falls back to a conservative re-bake, R54).
    ///
    /// # Errors
    /// Host failures.
    async fn watch_compare(
        &self,
        _workspace: WorkspaceId,
        _repo: &RepoRef,
        _base: &str,
        _head: &str,
    ) -> Result<Option<ChangedFiles>, OneError> {
        Ok(None)
    }

    /// File names directly under `dir` at `git_ref`, read with `workspace`'s watch credential
    /// (the registry read-back, R9). `Ok(None)` when this host cannot read that way, which skips
    /// the read-back; `Some(vec![])` when the directory is empty or absent.
    ///
    /// # Errors
    /// Host failures.
    async fn watch_list(
        &self,
        _workspace: WorkspaceId,
        _repo: &RepoRef,
        _dir: &str,
        _git_ref: &str,
    ) -> Result<Option<Vec<String>>, OneError> {
        Ok(None)
    }

    /// A text file at `git_ref`, read with `workspace`'s watch credential; `None` when absent or
    /// unreadable that way.
    ///
    /// # Errors
    /// Host failures.
    async fn watch_file(
        &self,
        _workspace: WorkspaceId,
        _repo: &RepoRef,
        _path: &str,
        _git_ref: &str,
    ) -> Result<Option<String>, OneError> {
        Ok(None)
    }

    /// Where a person installs the watch app for a repo (shown when a project has no watch).
    fn install_url(&self) -> Option<String> {
        None
    }

    /// Starts watching a repo just connected to one of `workspace`'s projects, as the person
    /// (`account`, a member of it): hosts without an app model (GitLab) add a push hook for that
    /// team here. By default an app installation already watches.
    ///
    /// # Errors
    /// Host failures (callers report them without failing the project).
    async fn watch_repo(
        &self,
        _workspace: WorkspaceId,
        _account: AccountId,
        _token: &str,
        _repo: &RepoRef,
    ) -> Result<(), OneError> {
        Ok(())
    }

    /// Recognises a repository URL of this host (a self-managed instance has its own address);
    /// `None` leaves it to the built-in parser.
    fn parse_url(&self, _url: &str) -> Option<RepoRef> {
        None
    }

    // ── as a workspace connection (spec 029 / H08 decision 6) ──────────────────────────────
    // Every method has a default answering `unsupported`, so a provider grows into them.

    /// Proves that `cx`'s credential may be linked to a workspace by `account` (decision 4): an
    /// app installation must be one the person's own token lists; a token must pass `whoami`
    /// and see at least one repository.
    ///
    /// # Errors
    /// [`OneError::Forbidden`] when the proof fails; [`OneError::NotConfigured`] when the host
    /// cannot link this kind of credential; host failures.
    async fn verify_link(
        &self,
        _account: AccountId,
        _cx: &SourceCx,
    ) -> Result<LinkProof, OneError> {
        Err(unsupported(self.id(), "verify_link"))
    }

    /// A new SSH key for a connection to this host (decision 13: the platform generates it, a
    /// person adds its public half to the server), named by `comment`.
    ///
    /// # Errors
    /// [`OneError::NotConfigured`] for a host that is not reached over SSH (the default).
    async fn new_ssh_key(&self, comment: &str) -> Result<Credential, OneError> {
        let _ = comment;
        Err(unsupported(self.id(), "new_ssh_key"))
    }

    /// Repositories the connection can read, filtered by a case-insensitive `query` on the
    /// name, newest activity first; `page` from 1.
    ///
    /// # Errors
    /// Host failures; [`OneError::Forbidden`] when the credential was revoked.
    async fn source_repos(
        &self,
        _cx: &SourceCx,
        _query: Option<&str>,
        _page: u32,
    ) -> Result<Vec<SourceRepo>, OneError> {
        Err(unsupported(self.id(), "source_repos"))
    }

    /// One repository as the connection sees it; `None` when it is gone or invisible.
    ///
    /// # Errors
    /// Host failures.
    async fn repo_info(
        &self,
        _cx: &SourceCx,
        _repo: &RepoRef,
    ) -> Result<Option<SourceRepo>, OneError> {
        Err(unsupported(self.id(), "repo_info"))
    }

    /// Branches with their heads.
    ///
    /// # Errors
    /// Host failures.
    async fn source_branches(
        &self,
        _cx: &SourceCx,
        _repo: &RepoRef,
    ) -> Result<Vec<RefInfo>, OneError> {
        Err(unsupported(self.id(), "source_branches"))
    }

    /// Tags with their commits, newest first; `page` from 1.
    ///
    /// # Errors
    /// Host failures.
    async fn tags(
        &self,
        _cx: &SourceCx,
        _repo: &RepoRef,
        _page: u32,
    ) -> Result<Vec<RefInfo>, OneError> {
        Err(unsupported(self.id(), "tags"))
    }

    /// The commit a ref points at (`main`, `refs/heads/main`, `refs/tags/v1`, or a full commit
    /// id the repository has); `None` when it does not exist.
    ///
    /// # Errors
    /// Host failures; [`OneError::Forbidden`] when access was revoked.
    async fn resolve_ref(
        &self,
        _cx: &SourceCx,
        _repo: &RepoRef,
        _git_ref: &str,
    ) -> Result<Option<String>, OneError> {
        Err(unsupported(self.id(), "resolve_ref"))
    }

    /// Entries under `path` (`""` = the root) at `git_ref`, recursively, at most `limit` (capped
    /// at [`source::TREE_LIMIT_MAX`]).
    ///
    /// # Errors
    /// Host failures.
    async fn list_tree(
        &self,
        _cx: &SourceCx,
        _repo: &RepoRef,
        _git_ref: &str,
        _path: &str,
        _limit: usize,
    ) -> Result<Vec<TreeEntry>, OneError> {
        Err(unsupported(self.id(), "list_tree"))
    }

    /// A file's bytes at `git_ref`; `None` when absent.
    ///
    /// # Errors
    /// [`too_large`] when it is larger than `max_bytes` (other refusals may be
    /// [`OneError::Invalid`] too: [`is_too_large`] tells them apart); host failures.
    async fn read_blob(
        &self,
        _cx: &SourceCx,
        _repo: &RepoRef,
        _git_ref: &str,
        _path: &str,
        _max_bytes: u64,
    ) -> Result<Option<Vec<u8>>, OneError> {
        Err(unsupported(self.id(), "read_blob"))
    }

    /// One commit; `None` when the repository does not have it.
    ///
    /// # Errors
    /// Host failures.
    async fn commit(
        &self,
        _cx: &SourceCx,
        _repo: &RepoRef,
        _sha: &str,
    ) -> Result<Option<CommitInfo>, OneError> {
        Err(unsupported(self.id(), "commit"))
    }

    /// Paths changed between two commits, read with the connection; `None` when the comparison
    /// is unavailable (the caller then treats the change as touching everything, decision 20).
    /// By default the watch's [`VcsProvider::watch_compare`].
    ///
    /// # Errors
    /// Host failures.
    async fn compare(
        &self,
        cx: &SourceCx,
        repo: &RepoRef,
        base: &str,
        head: &str,
    ) -> Result<Option<ChangedFiles>, OneError> {
        self.watch_compare(cx.workspace, repo, base, head).await
    }

    /// A credential for one clone of `repo` (decision 17): that one repository, read-only, valid
    /// at most `ttl` (capped at [`source::CLONE_TTL_MAX`]).
    ///
    /// # Errors
    /// Host failures; [`OneError::Forbidden`] when access was revoked.
    async fn clone_credential(
        &self,
        _cx: &SourceCx,
        _repo: &RepoRef,
        _ttl: time::Duration,
    ) -> Result<CloneCredential, OneError> {
        Err(unsupported(self.id(), "clone_credential"))
    }

    /// As [`VcsProvider::clone_credential`], also opening `submodules`: repositories of the same
    /// connection that the checkout's `.gitmodules` names (decision 16). The answer lists the
    /// ones it opens in [`CloneCredential::submodules`]. By default a host cannot widen a clone
    /// credential: no submodules is `clone_credential`, anything else is refused.
    ///
    /// # Errors
    /// [`OneError::Invalid`] naming a submodule the connection cannot open; host failures.
    async fn clone_credential_with(
        &self,
        cx: &SourceCx,
        repo: &RepoRef,
        submodules: &[RepoRef],
        ttl: time::Duration,
    ) -> Result<CloneCredential, OneError> {
        if submodules.is_empty() {
            self.clone_credential(cx, repo, ttl).await
        } else {
            Err(unsupported(self.id(), "clone credentials for submodules"))
        }
    }

    /// Creates, on the host, a read-only credential for clones of `repo` alone (decision 8: a
    /// GitLab project deploy token), named `name`. `None` when this host has no such thing (the
    /// caller then uses a deploy key or the connection's own credential).
    ///
    /// # Errors
    /// [`OneError::Forbidden`] without the permission (the caller falls back and warns); host
    /// failures.
    async fn provision_clone_token(
        &self,
        _cx: &SourceCx,
        _repo: &RepoRef,
        _name: &str,
    ) -> Result<Option<RepoCredential>, OneError> {
        Ok(None)
    }

    /// Revokes a credential [`VcsProvider::provision_clone_token`] created. By default nothing
    /// to revoke.
    ///
    /// # Errors
    /// Host failures.
    async fn revoke_clone_token(
        &self,
        _cx: &SourceCx,
        _repo: &RepoRef,
        _external_id: &str,
    ) -> Result<(), OneError> {
        Ok(())
    }

    /// A pull or merge request; `None` when absent.
    ///
    /// # Errors
    /// Host failures.
    async fn pull_request(
        &self,
        _cx: &SourceCx,
        _repo: &RepoRef,
        _number: u64,
    ) -> Result<Option<PullRequestInfo>, OneError> {
        Err(unsupported(self.id(), "pull_request"))
    }

    // ── changes Ever One proposes (spec 028 / H07 plan §2.3: GitOps targets) ──────────────────

    /// Creates the branch `name` at `from_sha`.
    ///
    /// # Errors
    /// [`OneError::Conflict`] when the branch exists; not found for an unknown commit; host
    /// failures.
    async fn create_branch(
        &self,
        _cx: &SourceCx,
        _repo: &RepoRef,
        _name: &str,
        _from_sha: &str,
    ) -> Result<(), OneError> {
        Err(unsupported(self.id(), "create_branch"))
    }

    /// Commits `files` on `branch` as one commit whose parent is `parent_sha`; answers the new
    /// commit. Never a force-push: a branch that moved past `parent_sha` refuses it.
    ///
    /// # Errors
    /// [`OneError::Conflict`] when `branch` is no longer at `parent_sha`; host failures.
    async fn commit_files(
        &self,
        _cx: &SourceCx,
        _repo: &RepoRef,
        _branch: &str,
        _parent_sha: &str,
        _files: &[FileChange],
        _message: &str,
    ) -> Result<String, OneError> {
        Err(unsupported(self.id(), "commit_files"))
    }

    /// Opens a change request from `head` into `base`.
    ///
    /// # Errors
    /// [`OneError::Conflict`] when one is already open for `head`; host failures.
    async fn open_change_request(
        &self,
        _cx: &SourceCx,
        _repo: &RepoRef,
        _head: &str,
        _base: &str,
        _title: &str,
        _body: &str,
    ) -> Result<ChangeRequest, OneError> {
        Err(unsupported(self.id(), "open_change_request"))
    }

    /// Where change request `number` stands; `None` when absent.
    ///
    /// # Errors
    /// Host failures.
    async fn change_request(
        &self,
        _cx: &SourceCx,
        _repo: &RepoRef,
        _number: u64,
    ) -> Result<Option<ChangeRequestState>, OneError> {
        Err(unsupported(self.id(), "change_request"))
    }

    /// Closes change request `number` unmerged, with `comment` (why: "superseded by #N").
    ///
    /// # Errors
    /// Not found for an unknown one; host failures.
    async fn close_change_request(
        &self,
        _cx: &SourceCx,
        _repo: &RepoRef,
        _number: u64,
        _comment: &str,
    ) -> Result<(), OneError> {
        Err(unsupported(self.id(), "close_change_request"))
    }

    /// Merges change request `number` into its base the way the host merges one a person
    /// approves, and answers the commit the base points at after. Only for a target that opted
    /// into merging its own proposals (spec 028, `auto_merge`); never forced past the host's rules.
    ///
    /// # Errors
    /// Conflict when it is not open or the host will not merge it (checks, conflicts, rules);
    /// not found for an unknown one; host failures.
    async fn merge_change_request(
        &self,
        _cx: &SourceCx,
        _repo: &RepoRef,
        _number: u64,
    ) -> Result<String, OneError> {
        Err(unsupported(self.id(), "merge_change_request"))
    }

    /// What `login` may do in `repo` (decision 22).
    ///
    /// # Errors
    /// Host failures.
    async fn author_permission(
        &self,
        _cx: &SourceCx,
        _repo: &RepoRef,
        _login: &str,
    ) -> Result<RepoPermission, OneError> {
        Err(unsupported(self.id(), "author_permission"))
    }

    // ── feedback on commits and pull requests (spec 033 / H12 §3.7; H10 deploy statuses) ──────

    /// Sets `status` on commit `sha` of `repo`: one per `status.context`, a later one replacing
    /// it.
    ///
    /// # Errors
    /// Not found for an unknown repository or commit; [`OneError::Forbidden`] without the
    /// permission (GitHub: `statuses: write`); host failures.
    async fn set_commit_status(
        &self,
        _cx: &SourceCx,
        _repo: &RepoRef,
        _sha: &str,
        _status: &CommitStatus,
    ) -> Result<(), OneError> {
        Err(unsupported(self.id(), "set_commit_status"))
    }

    /// Writes `body` as the one comment on pull request `number` that carries `marker`
    /// ([`with_marker`]): edits it in place, `known` (its ref from an earlier call) first, else
    /// the newest comment that carries `marker`; adds it when there is none. Answers the
    /// comment's ref.
    ///
    /// # Errors
    /// Not found for an unknown repository or pull request; [`OneError::Forbidden`] without the
    /// permission (GitHub: `pull_requests: write`); host failures.
    async fn upsert_pr_comment(
        &self,
        _cx: &SourceCx,
        _repo: &RepoRef,
        _number: u64,
        _marker: &str,
        _body: &str,
        _known: Option<&str>,
    ) -> Result<String, OneError> {
        Err(unsupported(self.id(), "upsert_pr_comment"))
    }

    /// Reports that `sha` is deployed (or deploying) to `environment`, at `url` once it is
    /// there: the host's own deployments (GitHub). Optional: a host without them answers
    /// unsupported, and the commit status stands alone.
    ///
    /// # Errors
    /// Not found for an unknown repository or commit; host failures.
    async fn report_deployment(
        &self,
        _cx: &SourceCx,
        _repo: &RepoRef,
        _sha: &str,
        _environment: &str,
        _state: CommitState,
        _url: Option<&str>,
    ) -> Result<(), OneError> {
        Err(unsupported(self.id(), "report_deployment"))
    }

    /// Creates (or finds) the webhook that delivers `events` of `repo` to this provider.
    ///
    /// # Errors
    /// [`OneError::Forbidden`] without the permission; host failures.
    async fn ensure_webhook(
        &self,
        _cx: &SourceCx,
        _repo: &RepoRef,
        _events: &[HookEvent],
    ) -> Result<HookRef, OneError> {
        Err(unsupported(self.id(), "ensure_webhook"))
    }

    /// Installs (or updates) `hook` on `repo`: the host then delivers `hook.events` to this
    /// provider's route for `hook.id`, authenticated with `hook.secret`. By default
    /// [`VcsProvider::ensure_webhook`] (a host whose hooks need no secret of the caller's).
    /// A host that delivers through an app installation answers [`unsupported`]: nothing to
    /// install.
    ///
    /// # Errors
    /// [`OneError::Forbidden`] without the permission; host failures.
    async fn install_webhook(
        &self,
        cx: &SourceCx,
        repo: &RepoRef,
        hook: &HookSpec,
    ) -> Result<HookRef, OneError> {
        self.ensure_webhook(cx, repo, &hook.events).await
    }

    /// Removes a webhook this provider installed (already gone counts as removed). By default
    /// nothing to remove.
    ///
    /// # Errors
    /// Host failures.
    async fn remove_webhook(
        &self,
        _cx: &SourceCx,
        _repo: &RepoRef,
        _hook: &HookRef,
    ) -> Result<(), OneError> {
        Ok(())
    }

    /// Registers a deploy key (decision 13).
    ///
    /// # Errors
    /// [`OneError::Forbidden`] without the permission; host failures.
    async fn add_deploy_key(
        &self,
        _cx: &SourceCx,
        _repo: &RepoRef,
        _public_key: &str,
        _read_only: bool,
    ) -> Result<KeyRef, OneError> {
        Err(unsupported(self.id(), "add_deploy_key"))
    }

    /// Removes a deploy key this provider registered.
    ///
    /// # Errors
    /// Host failures.
    async fn remove_deploy_key(
        &self,
        _cx: &SourceCx,
        _repo: &RepoRef,
        _key: &KeyRef,
    ) -> Result<(), OneError> {
        Err(unsupported(self.id(), "remove_deploy_key"))
    }

    /// A renewed credential when `cx`'s is about to lapse (the caller stores it); `None` when
    /// nothing needs renewing. By default nothing does.
    ///
    /// # Errors
    /// [`OneError::Forbidden`] when the host refused the renewal (reconnect).
    async fn refresh(&self, _cx: &SourceCx) -> Result<Option<Credential>, OneError> {
        Ok(None)
    }

    /// The host's page where a person authorizes the connection's OAuth application (decision
    /// 10), for `redirect_uri`, carrying the round trip's `state` and the PKCE `challenge` (S256).
    /// `None` when this host has no OAuth flow for connections.
    ///
    /// # Errors
    /// An instance address the network rules refuse.
    fn oauth_authorize_url(
        &self,
        _cx: &SourceCx,
        _redirect_uri: &str,
        _state: &str,
        _challenge: &str,
    ) -> Result<Option<String>, OneError> {
        Ok(None)
    }

    /// The form that registers a workspace's own App on this host (decision 7: GitHub's
    /// manifest flow, github.com or a GitHub Enterprise Server). `None` when the host has none.
    ///
    /// # Errors
    /// A web address the network rules refuse.
    fn app_manifest(
        &self,
        _request: &AppManifestRequest,
    ) -> Result<Option<AppManifestForm>, OneError> {
        Ok(None)
    }

    /// Turns the code the host sent back after the person created the App into the App's
    /// identity and secrets (once: the host forgets the code).
    ///
    /// # Errors
    /// [`OneError::Forbidden`] for a code the host refused; host failures.
    async fn convert_app_manifest(
        &self,
        _api_base: &str,
        _code: &str,
    ) -> Result<RegisteredApp, OneError> {
        Err(unsupported(self.id(), "convert_app_manifest"))
    }

    /// Exchanges the code the host sent back to `redirect_uri` for the application's grant: the
    /// connection's credential with it ([`Credential::OauthApp`] with `grant`), to be proved with
    /// [`VcsProvider::verify_link`] and stored by the caller.
    ///
    /// # Errors
    /// [`OneError::Forbidden`] when the host refused the code; host failures.
    async fn oauth_exchange(
        &self,
        _cx: &SourceCx,
        _code: &str,
        _verifier: &str,
        _redirect_uri: &str,
    ) -> Result<Credential, OneError> {
        Err(unsupported(self.id(), "oauth_exchange"))
    }

    /// Public repositories whose name matches `query` (case-insensitive), the best matches first;
    /// `page` from 1. `cx` carries [`Credential::None`] and, for a self-managed host, its address:
    /// a search never needs a connection (spec 083 / H62 decision 3). By default the host cannot
    /// search.
    ///
    /// # Errors
    /// [`OneError::NotConfigured`] when the host cannot search; host failures.
    async fn search_public(
        &self,
        _cx: &SourceCx,
        _query: &str,
        _page: u32,
    ) -> Result<Vec<SourceRepo>, OneError> {
        Err(unsupported(self.id(), "search_public"))
    }

    /// Whether [`VcsProvider::search_public`] answers on this host: the deploy screen offers only
    /// the hosts that search (spec 083 / H62). A host that implements the search says so; by
    /// default a host cannot search.
    fn searches_public(&self) -> bool {
        false
    }
}

/// The shared registry of configured hosts.
#[derive(Clone, Default)]
pub struct VcsProviders {
    inner: Arc<RwLock<Vec<Arc<dyn VcsProvider>>>>,
}

impl std::fmt::Debug for VcsProviders {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VcsProviders").finish_non_exhaustive()
    }
}

impl VcsProviders {
    /// An empty registry.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds a provider (replacing one with the same id).
    pub fn register(&self, provider: Arc<dyn VcsProvider>) {
        let mut list = self.inner.write().unwrap_or_else(PoisonError::into_inner);
        list.retain(|p| p.id() != provider.id());
        list.push(provider);
    }

    /// A provider by id.
    #[must_use]
    pub fn get(&self, id: &str) -> Option<Arc<dyn VcsProvider>> {
        self.inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .find(|p| p.id() == id)
            .cloned()
    }

    /// `(id, label)` of every provider that searches public repositories
    /// ([`VcsProvider::searches_public`]).
    #[must_use]
    pub fn searching(&self) -> Vec<(String, String)> {
        self.inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .filter(|p| p.searches_public())
            .map(|p| (p.id().to_owned(), p.label().to_owned()))
            .collect()
    }

    /// `(id, label)` of every provider.
    #[must_use]
    pub fn list(&self) -> Vec<(String, String)> {
        self.inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .map(|p| (p.id().to_owned(), p.label().to_owned()))
            .collect()
    }
}

/// Repo-name rule shared by every host (and the registry): lower-case, runs of anything outside
/// `[a-z0-9]` become one `-`, trimmed, at most 100 characters.
#[must_use]
pub fn repo_slug(name: &str) -> String {
    let mut out = String::new();
    let mut dash = false;
    for c in name.trim().to_lowercase().chars() {
        if c.is_ascii_lowercase() || c.is_ascii_digit() {
            out.push(c);
            dash = false;
        } else if !dash && !out.is_empty() {
            out.push('-');
            dash = true;
        }
    }
    let trimmed = out.trim_end_matches('-');
    trimmed
        .chars()
        .take(100)
        .collect::<String>()
        .trim_end_matches('-')
        .to_owned()
}

/// Parses `https://github.com/o/r(.git)`, `git@github.com:o/r(.git)` or `o/r` into
/// `(host, owner, repo)` for the hosts this build knows (`github.com` → `github`).
#[must_use]
pub fn parse_repo_url(input: &str) -> Option<(String, String, String)> {
    let s = input.trim().trim_end_matches('/');
    let s = s.strip_suffix(".git").unwrap_or(s);
    let (host, path) = if let Some(rest) = s.strip_prefix("git@") {
        let (host, path) = rest.split_once(':')?;
        (host.to_owned(), path.to_owned())
    } else if let Some(rest) = s
        .strip_prefix("https://")
        .or_else(|| s.strip_prefix("http://"))
    {
        let (host, path) = rest.split_once('/')?;
        (host.to_owned(), path.to_owned())
    } else {
        ("github.com".to_owned(), s.to_owned())
    };
    let host = match host.trim_start_matches("www.") {
        "github.com" => "github",
        "gitlab.com" => "gitlab",
        _ => return None,
    };
    let parts: Vec<&str> = path.split('/').filter(|p| !p.is_empty()).collect();
    // GitLab namespaces nest (`group/sub/repo`); GitHub has exactly `owner/repo`.
    let (owner, repo) = match (host, parts.as_slice()) {
        (_, [owner, repo]) => ((*owner).to_owned(), (*repo).to_owned()),
        ("gitlab", [groups @ .., repo]) if groups.len() > 1 && !groups.contains(&"-") => {
            (groups.join("/"), (*repo).to_owned())
        }
        _ => return None,
    };
    Some((host.to_owned(), owner, repo))
}

#[cfg(test)]
mod tests {
    use super::{UserGrant, UserLink, is_too_large, parse_repo_url, repo_slug, too_large};
    use ever_one_core::OneError;

    #[test]
    fn a_file_too_large_is_told_from_the_other_refusals_of_a_read() {
        assert!(is_too_large(&too_large(Some(300), 256)));
        assert!(is_too_large(&too_large(None, 256)));
        assert!(!is_too_large(&OneError::invalid(
            "a GitLab connection is a token or none, not `installation`"
        )));
        assert!(!is_too_large(&OneError::not_found("the file")));
    }

    #[test]
    fn a_link_is_usable_while_a_token_can_be_had() {
        let now = time::OffsetDateTime::now_utc();
        let link = |expires_at, renewable| UserLink {
            login: "octo".into(),
            expires_at,
            renewable,
        };
        let later = now + time::Duration::hours(1);
        let earlier = now - time::Duration::hours(1);
        assert!(link(Some(later), false).usable(now, false));
        assert!(
            link(Some(earlier), true).usable(now, false),
            "a refresh renews it"
        );
        assert!(
            !link(Some(earlier), false).usable(now, false),
            "lapsed, nothing to renew it"
        );
        assert!(
            !link(None, false).usable(now, false),
            "never expires: not handed out"
        );
        assert!(
            link(None, false).usable(now, true),
            "unless the operator allows it"
        );
    }

    #[test]
    fn a_grant_never_prints_its_token() {
        let grant = UserGrant {
            token: "ghu_secret".into(),
            login: Some("octo".into()),
            expires_at: None,
        };
        let printed = format!("{grant:?}");
        assert!(!printed.contains("ghu_secret"), "{printed}");
        assert!(printed.contains("octo"));
    }

    #[test]
    fn slugs_follow_the_labs_rule() {
        assert_eq!(repo_slug("  Acme Careers! "), "acme-careers");
        assert_eq!(repo_slug("a__b--c"), "a-b-c");
        assert_eq!(repo_slug("!!!"), "");
        assert_eq!(repo_slug(&"x".repeat(150)).len(), 100);
    }

    #[test]
    fn repo_urls_parse_in_every_spelling() {
        let want = Some(("github".to_owned(), "acme".to_owned(), "site".to_owned()));
        assert_eq!(parse_repo_url("https://github.com/acme/site"), want);
        assert_eq!(
            parse_repo_url("https://www.github.com/acme/site.git/"),
            want
        );
        assert_eq!(parse_repo_url("git@github.com:acme/site.git"), want);
        assert_eq!(parse_repo_url("acme/site"), want);
        assert_eq!(parse_repo_url("https://example.com/acme/site"), None);
        assert_eq!(
            parse_repo_url("https://github.com/acme/site/tree/main"),
            None
        );
    }
}
