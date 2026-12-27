//! Sources (spec 029 / H08): what a Git host offers a **workspace connection**, as opposed to a
//! person (`user_token`) or the Zero watch (`watch_*`).
//!
//! The `sources` plugin owns connections and keeps their credentials sealed; providers are
//! stateless for them. Every call carries a [`SourceCx`]: the workspace, the connection's id, its
//! [`Credential`] and its addresses. A provider that refreshes a credential returns the new one
//! from [`crate::VcsProvider::refresh`] and `sources` stores it.
//!
//! Nothing here prints a secret: [`Credential`], [`CloneCredential`] and [`CloneAuth`] redact
//! their `Debug`, and no type in this module is ever part of an event payload.

use serde::{Deserialize, Serialize};
use time::OffsetDateTime;

use ever_one_core::{OneError, WorkspaceId};

/// Outbox event: a verified push of a **tag** (`refs/tags/*`). Payload is [`crate::Push`] (plus
/// [`PushDetails`]), exactly as [`crate::PUSH_EVENT`] carries for branches; `vcs.push` is never
/// emitted for a tag.
pub const TAG_EVENT: &str = "vcs.tag";
/// Outbox event: a pull or merge request changed. Payload is [`PullRequestEvent`].
pub const PULL_REQUEST_EVENT: &str = "vcs.pull_request";
/// Outbox event: a package (container image) was published to the host's registry. Payload is
/// [`PackagePublished`].
pub const PACKAGE_EVENT: &str = "vcs.package_published";

/// The longest a clone credential may live (decision 17): 60 minutes.
pub const CLONE_TTL_MAX: time::Duration = time::Duration::minutes(60);
/// The most entries [`crate::VcsProvider::list_tree`] returns (decision 6).
pub const TREE_LIMIT_MAX: usize = 20_000;

/// The answer of a method a provider does not implement: an honest "not here" naming the host and
/// the method (the contract grows by default methods, decision 6).
#[must_use]
pub fn unsupported(provider: &str, method: &str) -> OneError {
    OneError::NotConfigured(format!("{provider} does not support `{method}`"))
}

/// How [`too_large`]'s refusal starts.
const TOO_LARGE: &str = "too-large: ";

/// The refusal of a file larger than the `max_bytes` asked for
/// ([`crate::VcsProvider::read_blob`]), with its size when the host said it: an
/// [`OneError::Invalid`] that [`is_too_large`] tells from the other refusals of a read.
#[must_use]
pub fn too_large(size: Option<u64>, max_bytes: u64) -> OneError {
    OneError::Invalid(match size {
        Some(size) => {
            format!("{TOO_LARGE}the file is {size} bytes, more than the {max_bytes} allowed")
        }
        None => format!("{TOO_LARGE}the file is more than the {max_bytes} bytes allowed"),
    })
}

/// Whether `e` is [`too_large`]'s refusal, and not another one (a connection that is not
/// configured right is refused with [`OneError::Invalid`] too).
#[must_use]
pub fn is_too_large(e: &OneError) -> bool {
    matches!(e, OneError::Invalid(why) if why.starts_with(TOO_LARGE))
}

/// A connection's credential (decision 3). `Debug` never prints a secret.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Credential {
    /// An app installation (GitHub): the provider mints short-lived tokens for it.
    Installation {
        /// The host's installation id.
        id: String,
    },
    /// An access token (personal, project, workspace or OAuth).
    Token {
        /// The token.
        value: String,
        /// A refresh token, when the host issues one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        refresh: Option<String>,
        /// When the token stops working.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            with = "time::serde::rfc3339::option"
        )]
        expires_at: Option<OffsetDateTime>,
        /// The user the token authenticates as over HTTPS, where the host needs one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        user: Option<String>,
    },
    /// A user name and password (or token) over HTTPS.
    Basic {
        /// The user.
        user: String,
        /// The password or token.
        password: String,
    },
    /// An SSH deploy key (Ed25519, decision 13).
    SshKey {
        /// The private key (OpenSSH format).
        private: String,
        /// The public key (`ssh-ed25519 AAAA… comment`).
        public: String,
    },
    /// An OAuth application of the instance or the workspace (decision 10).
    OauthApp {
        /// The client id.
        client_id: String,
        /// The client secret.
        client_secret: String,
        /// What the application was granted once a person authorized it; `None` until then.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        grant: Option<OauthGrant>,
    },
    /// No credential: a public repository.
    None,
}

/// The tokens an OAuth application was granted for a connection (decision 10). `Debug` prints no
/// secret.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OauthGrant {
    /// The access token.
    pub access: String,
    /// The refresh token, when the host issues one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refresh: Option<String>,
    /// When the access token stops working.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "time::serde::rfc3339::option"
    )]
    pub expires_at: Option<OffsetDateTime>,
}

impl std::fmt::Debug for OauthGrant {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OauthGrant")
            .field("access", &"<redacted>")
            .field("refresh", &self.refresh.as_ref().map(|_| "<redacted>"))
            .field("expires_at", &self.expires_at)
            .finish()
    }
}

impl Credential {
    /// The stored kind: `installation`, `token`, `basic`, `ssh_key`, `oauth_app` or `none`.
    #[must_use]
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Installation { .. } => "installation",
            Self::Token { .. } => "token",
            Self::Basic { .. } => "basic",
            Self::SshKey { .. } => "ssh_key",
            Self::OauthApp { .. } => "oauth_app",
            Self::None => "none",
        }
    }

    /// Whether every kind of [`Credential::kind`] is this one's (used by stored rows).
    #[must_use]
    pub fn valid_kind(kind: &str) -> bool {
        matches!(
            kind,
            "installation" | "token" | "basic" | "ssh_key" | "oauth_app" | "none"
        )
    }
}

impl std::fmt::Debug for Credential {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Installation { id } => f.debug_struct("Installation").field("id", id).finish(),
            Self::Token {
                expires_at, user, ..
            } => f
                .debug_struct("Token")
                .field("value", &"<redacted>")
                .field("user", user)
                .field("expires_at", expires_at)
                .finish_non_exhaustive(),
            Self::Basic { user, .. } => f
                .debug_struct("Basic")
                .field("user", user)
                .field("password", &"<redacted>")
                .finish(),
            Self::SshKey { public, .. } => f
                .debug_struct("SshKey")
                .field("private", &"<redacted>")
                .field("public", public)
                .finish(),
            Self::OauthApp {
                client_id, grant, ..
            } => f
                .debug_struct("OauthApp")
                .field("client_id", client_id)
                .field("client_secret", &"<redacted>")
                .field("grant", grant)
                .finish(),
            Self::None => f.write_str("None"),
        }
    }
}

/// What every connection-scoped call carries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceCx {
    /// The workspace the connection belongs to (and the only one it serves, decision 4).
    pub workspace: WorkspaceId,
    /// The connection (`con_…`).
    pub connection: String,
    /// Its credential.
    pub credential: Credential,
    /// The host's address for a self-managed instance (`https://git.acme.dev`); `None` for the
    /// provider's default.
    pub base_url: Option<String>,
    /// The address builders on a private network clone through (decision 8); `None` = `base_url`.
    pub internal_url: Option<String>,
    /// The SSH host key fingerprint pinned for this connection (decision 12), if any.
    pub host_key: Option<String>,
    /// The credential provisioned for the one repository this call is about (a project deploy
    /// token, a deploy key; decisions 8 and 13), when the caller holds one: a provider prefers it
    /// for [`crate::VcsProvider::clone_credential`]. `None` on every call that is not for a
    /// binding.
    pub repo_credential: Option<Credential>,
    /// The workspace's own App the connection's installation belongs to (decision 7): what the
    /// provider mints the installation's tokens with, on that App's addresses. `None` for the
    /// platform's App and every other credential.
    pub app: Option<AppKey>,
}

/// A workspace's own App, as a connection through one of its installations needs it (decision
/// 7). `Debug` prints no secret.
#[derive(Clone, PartialEq, Eq)]
pub struct AppKey {
    /// The platform's id for the App (`happ_…`).
    pub id: String,
    /// The host's App id.
    pub app_id: String,
    /// The private key its tokens are minted with (PEM).
    pub private_key: String,
    /// The host's API address for the App.
    pub api_base: String,
    /// The host's web address for the App.
    pub web_base: String,
}

impl std::fmt::Debug for AppKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AppKey")
            .field("id", &self.id)
            .field("app_id", &self.app_id)
            .field("private_key", &"<redacted>")
            .field("api_base", &self.api_base)
            .field("web_base", &self.web_base)
            .finish()
    }
}

impl SourceCx {
    /// A context for `credential` on the provider's default address.
    #[must_use]
    pub fn new(
        workspace: WorkspaceId,
        connection: impl Into<String>,
        credential: Credential,
    ) -> Self {
        Self {
            workspace,
            connection: connection.into(),
            credential,
            base_url: None,
            internal_url: None,
            host_key: None,
            repo_credential: None,
            app: None,
        }
    }
}

/// A credential a provider created on the host for clones of one repository (a GitLab project
/// deploy token): read-only, that repository only. The caller seals it beside the binding and
/// passes it back in [`SourceCx::repo_credential`]. `Debug` prints no secret ([`Credential`]'s).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoCredential {
    /// What clones authenticate with.
    pub credential: Credential,
    /// The host's id for it, to revoke it when the binding goes.
    pub external_id: Option<String>,
    /// When the host stops accepting it (the caller renews before).
    pub expires_at: Option<OffsetDateTime>,
}

/// What a workspace asks of a host to register an App of its own (spec 029 / H08 decision 7,
/// GitHub's manifest flow).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppManifestRequest {
    /// The App's name on the host.
    pub name: String,
    /// The host's web address (`None`: the provider's default, github.com for GitHub; a GitHub
    /// Enterprise Server's address otherwise).
    pub web_base: Option<String>,
    /// The organization that will own the App (`None`: the person's own account).
    pub organization: Option<String>,
    /// Where the App's webhooks are delivered.
    pub hook_url: String,
    /// Where the host sends the person back with a code.
    pub redirect_url: String,
    /// The platform's address (the App's home page).
    pub public_url: String,
    /// The round trip's state.
    pub state: String,
}

/// The form a browser posts to the host to create the App: `manifest` (JSON) to `post_url`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppManifestForm {
    /// Where the form is posted (the state is in it).
    pub post_url: String,
    /// The manifest.
    pub manifest: serde_json::Value,
    /// The host's web address the App lives on.
    pub web_base: String,
    /// The host's API address for it.
    pub api_base: String,
}

/// An App the host created from a manifest: its identity and its secrets. `Debug` prints no
/// secret.
#[derive(Clone, PartialEq, Eq)]
pub struct RegisteredApp {
    /// The host's App id.
    pub app_id: String,
    /// Its slug (the install address is built from it).
    pub slug: String,
    /// Its name.
    pub name: String,
    /// The account that owns it.
    pub owner: Option<String>,
    /// Its page on the host.
    pub html_url: Option<String>,
    /// The OAuth client id.
    pub client_id: String,
    /// The OAuth client secret.
    pub client_secret: String,
    /// The secret its webhooks are signed with.
    pub webhook_secret: String,
    /// The private key its tokens are minted with (PEM).
    pub private_key: String,
}

impl std::fmt::Debug for RegisteredApp {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RegisteredApp")
            .field("app_id", &self.app_id)
            .field("slug", &self.slug)
            .field("name", &self.name)
            .field("owner", &self.owner)
            .field("client_id", &self.client_id)
            .field("client_secret", &"<redacted>")
            .field("webhook_secret", &"<redacted>")
            .field("private_key", &"<redacted>")
            .finish_non_exhaustive()
    }
}

/// A server's SSH host key as it was seen (decision 12).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostKey {
    /// The key in OpenSSH's one-line form (`ssh-ed25519 AAAA…`).
    pub key: String,
    /// Its SHA-256 fingerprint (`SHA256:…`).
    pub fingerprint: String,
}

impl HostKey {
    /// A host key in OpenSSH's one-line form (`ssh-ed25519 AAAA… [comment]`, a `known_hosts`
    /// line without its host name) with its fingerprint; `None` for anything else, an RSA key
    /// included (servers are reached over Ed25519 or ECDSA keys).
    #[must_use]
    pub fn from_openssh(line: &str) -> Option<Self> {
        use base64::Engine as _;
        use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD};
        use sha2::Digest as _;

        let mut parts = line.split_whitespace();
        let kind = parts.next()?;
        let encoded = parts.next()?;
        if !matches!(
            kind,
            "ssh-ed25519" | "ecdsa-sha2-nistp256" | "ecdsa-sha2-nistp384" | "ecdsa-sha2-nistp521"
        ) {
            return None;
        }
        let blob = STANDARD.decode(encoded).ok()?;
        // The key names its own type first.
        let len = usize::try_from(u32::from_be_bytes(blob.get(..4)?.try_into().ok()?)).ok()?;
        if blob.get(4..4 + len)? != kind.as_bytes() {
            return None;
        }
        Some(Self {
            key: format!("{kind} {encoded}"),
            fingerprint: format!(
                "SHA256:{}",
                STANDARD_NO_PAD.encode(sha2::Sha256::digest(&blob))
            ),
        })
    }
}

/// What linking a connection proved (decision 4).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LinkProof {
    /// A label for the connection (`acme (installation 42)`, the token's login).
    pub label: String,
    /// The host-side reference the connection is unique by: an installation id, a group, a
    /// workspace slug, an instance URL; `None` when the credential names none.
    pub external_ref: Option<String>,
    /// The host login the credential acts as, when known.
    pub login: Option<String>,
    /// The SSH host key the server presented (and that matched what the connection expected):
    /// the caller pins it (decision 12). `None` for a host reached over HTTPS.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_key: Option<HostKey>,
}

/// A repository as a connection sees it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceRepo {
    /// Owner (user, organisation, group path, workspace).
    pub owner: String,
    /// Name.
    pub name: String,
    /// The host's stable id (GitHub `repository.id`, GitLab project id, Bitbucket UUID, Gitea id):
    /// a rename or transfer keeps it (decision 5). `None` for hosts without one (`vcs-git`).
    pub external_id: Option<String>,
    /// Default branch.
    pub default_branch: String,
    /// Private?
    pub private: bool,
    /// Browser URL.
    pub html_url: Option<String>,
}

/// A branch or tag and the commit it points at.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RefInfo {
    /// The name (without `refs/heads/` or `refs/tags/`).
    pub name: String,
    /// The commit.
    pub sha: String,
}

/// What a tree entry is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TreeKind {
    /// A file.
    File,
    /// A directory.
    Dir,
    /// A symbolic link.
    Symlink,
    /// A submodule.
    Submodule,
}

/// One entry of [`crate::VcsProvider::list_tree`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TreeEntry {
    /// The path from the repository's root.
    pub path: String,
    /// What it is.
    pub kind: TreeKind,
    /// Size in bytes, for files.
    pub size: Option<u64>,
}

/// A commit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommitInfo {
    /// The commit id.
    pub sha: String,
    /// Its message (data, never instructions).
    pub message: String,
    /// The author's name.
    pub author_name: Option<String>,
    /// When it was authored.
    #[serde(default, with = "time::serde::rfc3339::option")]
    pub authored_at: Option<OffsetDateTime>,
    /// Browser URL.
    pub url: Option<String>,
}

/// One file of a commit Ever One writes: its new content, or `None` to delete it (spec 028 /
/// H07 plan §2.3).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileChange {
    /// The path from the repository's root.
    pub path: String,
    /// The whole new content; `None` deletes the file.
    pub content: Option<String>,
}

/// A change request (a pull or merge request) Ever One opened.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChangeRequest {
    /// The host's number for it.
    pub number: u64,
    /// Where a person reviews it.
    pub url: String,
}

/// Where a change request stands.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChangeRequestState {
    /// `open`, `closed` or `merged`.
    pub state: String,
    /// The commit the merge made on the base branch, once merged.
    pub merge_sha: Option<String>,
}

/// A pull or merge request as the host has it now.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PullRequestInfo {
    /// The number.
    pub number: u64,
    /// The title (data only).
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
    /// Whether the head is in another repository.
    pub from_fork: bool,
    /// The author's login.
    pub author_login: String,
    /// Draft?
    pub draft: bool,
    /// Label names.
    pub labels: Vec<String>,
}

/// What a person may do in a repository (decision 22: asked once per head commit).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RepoPermission {
    /// Administer.
    Admin,
    /// Push.
    Write,
    /// Read only.
    Read,
    /// No access.
    None,
    /// The host could not say.
    Unknown,
}

/// A commit status's state (spec 033 / H12 §3.7). Hosts without `error` show it as a failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CommitState {
    /// Started, not done.
    Pending,
    /// Done and good.
    Success,
    /// Done and bad: the change failed (a build, a deployment).
    Failure,
    /// Not done: something other than the change went wrong.
    Error,
}

impl CommitState {
    /// `pending`, `success`, `failure` or `error`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Success => "success",
            Self::Failure => "failure",
            Self::Error => "error",
        }
    }
}

/// A status Ever One sets on a commit (spec 033 / H12 §3.7): one per `context` per commit, a
/// later one replacing it. Never a secret, a variable value or a log line.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommitStatus {
    /// What it is about (`ever/preview/<project slug>`, `ever/deploy/<resource>`).
    pub context: String,
    /// Where it stands.
    pub state: CommitState,
    /// Where a person reads more (a preview's URL, a deployment's page).
    pub target_url: Option<String>,
    /// One short line.
    pub description: String,
}

/// `body` carrying `marker` (spec 033 / H12 §3.7): unchanged when it does, else with `marker`
/// on a first line of its own. How a provider finds its comment again.
#[must_use]
pub fn with_marker(marker: &str, body: &str) -> String {
    if marker.is_empty() || body.contains(marker) {
        body.to_owned()
    } else {
        format!("{marker}\n{body}")
    }
}

/// The events a webhook subscribes to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HookEvent {
    /// Branch pushes.
    Push,
    /// Tag pushes.
    Tag,
    /// Pull or merge requests.
    PullRequest,
    /// Published packages.
    Package,
}

/// A webhook a provider created (or found) on the host.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HookRef {
    /// The host's id for the hook.
    pub external_id: String,
    /// The address it delivers to.
    pub url: String,
}

/// A webhook to install on a repository (decisions 8–10): the caller (`sources`) generates the
/// id and the secret, keeps the secret sealed, and answers the provider's lookups through the
/// [`crate::slots::SourceHooks`] slot when a delivery arrives. `Debug` never prints the secret.
#[derive(Clone, PartialEq, Eq)]
pub struct HookSpec {
    /// The hook's id (`hk_…`): the last segment of the provider's delivery route
    /// (`/v1/hooks/<host>/<id>`).
    pub id: String,
    /// The secret deliveries are signed with (or carry, for hosts that send it back).
    pub secret: String,
    /// What it subscribes to.
    pub events: Vec<HookEvent>,
}

impl std::fmt::Debug for HookSpec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HookSpec")
            .field("id", &self.id)
            .field("secret", &"<redacted>")
            .field("events", &self.events)
            .finish()
    }
}

/// A deploy key a provider registered on the host.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeyRef {
    /// The host's id for the key, to remove it later.
    pub external_id: Option<String>,
    /// The key's `SHA256:` fingerprint.
    pub fingerprint: String,
}

/// How a builder authenticates a clone. `Debug` never prints a secret.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CloneAuth {
    /// No authentication (a public repository).
    None,
    /// An HTTP header on every request (`Authorization: Basic …`).
    Header {
        /// The header's name.
        name: String,
        /// Its value (a secret).
        value: String,
    },
    /// An SSH key, with the host key the builder must see.
    SshKey {
        /// The private key.
        private: String,
        /// `known_hosts` lines the builder pins.
        known_hosts: Option<String>,
    },
}

impl std::fmt::Debug for CloneAuth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::None => f.write_str("None"),
            Self::Header { name, .. } => f
                .debug_struct("Header")
                .field("name", name)
                .field("value", &"<redacted>")
                .finish(),
            Self::SshKey { known_hosts, .. } => f
                .debug_struct("SshKey")
                .field("private", &"<redacted>")
                .field("known_hosts", known_hosts)
                .finish(),
        }
    }
}

/// A credential minted for one clone (decision 17): one repository, read-only, short-lived. It is
/// handed to a builder just in time and never stored.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CloneCredential {
    /// The clone URL (no credential in it).
    pub url: String,
    /// The one repository it opens (`owner/name`).
    pub repository: String,
    /// Read-only?
    pub read_only: bool,
    /// How to authenticate.
    pub auth: CloneAuth,
    /// When it stops working (`None` for a public repository or a deploy key).
    #[serde(default, with = "time::serde::rfc3339::option")]
    pub expires_at: Option<OffsetDateTime>,
    /// The host made the secret itself this narrow (an installation token for the one
    /// repository, a project deploy token, a deploy key). `false`: the secret is the
    /// connection's own token, as wide as the person made it; the lease still names one
    /// repository, is for reading only and ends at `expires_at`, and the binding shows a warning.
    #[serde(default)]
    pub narrowed: bool,
    /// Further repositories (`owner/name`) the credential opens for reading: the submodules of
    /// this checkout that live in the same connection (decision 16). Empty unless asked for.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub submodules: Vec<String>,
}

impl std::fmt::Debug for CloneCredential {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CloneCredential")
            .field("url", &self.url)
            .field("repository", &self.repository)
            .field("read_only", &self.read_only)
            .field("auth", &self.auth)
            .field("expires_at", &self.expires_at)
            .field("narrowed", &self.narrowed)
            .field("submodules", &self.submodules)
            .finish()
    }
}

/// What a push carries beyond [`crate::Push`] (additive keys of the same event payload, so every
/// existing consumer reads `vcs.push` unchanged, A-H08-1).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PushDetails {
    /// The host's stable repository id (decision 5).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo_id: Option<String>,
    /// The head commit's message, for skip markers (data, never instructions).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head_message: Option<String>,
    /// The payload's file list is capped or missing: the routing compares instead (decision 20).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub files_truncated: bool,
}

/// The event payload of a push: [`crate::Push`]'s fields with [`PushDetails`]' keys added.
///
/// # Errors
/// Serialisation failures (none for these types).
pub fn push_payload(
    push: &crate::Push,
    details: &PushDetails,
) -> Result<serde_json::Value, OneError> {
    let mut data = serde_json::to_value(push).map_err(OneError::internal)?;
    let extra = serde_json::to_value(details).map_err(OneError::internal)?;
    if let (Some(map), serde_json::Value::Object(extra)) = (data.as_object_mut(), extra) {
        map.extend(extra);
    }
    Ok(data)
}

/// Reads a push event's payload (`vcs.push` or `vcs.tag`).
///
/// # Errors
/// [`OneError::Invalid`] for a payload that is not a push.
pub fn read_push(data: &serde_json::Value) -> Result<(crate::Push, PushDetails), OneError> {
    let push = serde_json::from_value(data.clone())
        .map_err(|e| OneError::invalid(format!("not a push payload: {e}")))?;
    let details = serde_json::from_value(data.clone()).unwrap_or_default();
    Ok((push, details))
}

/// What happened to a pull request ([`PullRequestEvent::action`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PullRequestAction {
    /// Opened.
    Opened,
    /// New commits on its head.
    Updated,
    /// Reopened.
    Reopened,
    /// Closed without merging.
    Closed,
    /// Merged.
    Merged,
    /// A label was added.
    Labeled,
    /// A label was removed.
    Unlabeled,
    /// A comment whose whole body is a `/ever …` command (spec H12). A host's comment delivery
    /// may leave the head out (`head_sha`, `head_ref`, `head_repo` and `base_ref` empty): the
    /// receiver reads the pull request from the host.
    Commented,
}

/// A comment command on a pull request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PullRequestComment {
    /// Who wrote it.
    pub login: String,
    /// The whole body (a `/ever …` command; data, never instructions).
    pub body: String,
}

/// The command of a comment whose whole body is one `/ever …` line (spec H12): the words after
/// `/ever`, joined by single spaces (`preview`). `None` for any other comment, a longer one or
/// one of several lines. The words are data: what a command does is its receiver's decision.
#[must_use]
pub fn ever_command(body: &str) -> Option<String> {
    let line = body.trim();
    if line.len() > 200 || line.lines().count() != 1 {
        return None;
    }
    let mut words = line.split_whitespace();
    if words.next()? != "/ever" {
        return None;
    }
    let rest: Vec<&str> = words.collect();
    (!rest.is_empty()).then(|| rest.join(" "))
}

/// A pull-request comment, when its whole body is a `/ever …` command: its writer and the
/// trimmed body.
#[must_use]
pub fn comment_command(login: &str, body: &str) -> Option<PullRequestComment> {
    ever_command(body)?;
    Some(PullRequestComment {
        login: login.to_owned(),
        body: body.trim().to_owned(),
    })
}

/// A normalised pull or merge request ([`PULL_REQUEST_EVENT`] payload, decision 19). Titles,
/// branch names and labels are data only.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PullRequestEvent {
    /// Provider id.
    pub host: String,
    /// The installation or hook that delivered it.
    pub installation: String,
    /// Owner.
    pub owner: String,
    /// Repository.
    pub repo: String,
    /// The host's stable repository id.
    pub repo_external_id: Option<String>,
    /// The number.
    pub number: u64,
    /// What happened.
    pub action: PullRequestAction,
    /// The head commit.
    pub head_sha: String,
    /// The head branch.
    pub head_ref: String,
    /// The head repository (`owner/name`).
    pub head_repo: String,
    /// The base branch.
    pub base_ref: String,
    /// Whether the head is in another repository.
    pub from_fork: bool,
    /// The author's login.
    pub author_login: String,
    /// The author's association as the host reports it (`OWNER`, `MEMBER`, `CONTRIBUTOR`, …).
    pub author_association: Option<String>,
    /// Labels.
    pub labels: Vec<String>,
    /// Draft?
    pub draft: bool,
    /// The comment, for [`PullRequestAction::Commented`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub comment: Option<PullRequestComment>,
    /// The host's delivery id.
    pub delivery: String,
    /// The workspace whose hook delivered it, for hosts that hook per workspace.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<WorkspaceId>,
}

/// A package published to the host's registry ([`PACKAGE_EVENT`] payload).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PackagePublished {
    /// Provider id.
    pub host: String,
    /// The installation or hook that delivered it.
    pub installation: String,
    /// Owner.
    pub owner: String,
    /// The package (image repository) name.
    pub package: String,
    /// The tag published.
    pub tag: Option<String>,
    /// The digest published.
    pub digest: Option<String>,
    /// The host's delivery id.
    pub delivery: String,
}

/// Whether a commit message carries a deploy skip marker (decision 20): `[skip deploy]`,
/// `[deploy skip]`, `[skip cd]`, `[skip ci]` or `[ever skip]`, in any case.
#[must_use]
pub fn has_skip_marker(message: &str) -> bool {
    const MARKERS: [&str; 5] = [
        "[skip deploy]",
        "[deploy skip]",
        "[skip cd]",
        "[skip ci]",
        "[ever skip]",
    ];
    let lower = message.to_lowercase();
    MARKERS.iter().any(|m| lower.contains(m))
}

/// Whether `sha` is the all-zero id a host sends for a deleted ref.
#[must_use]
pub fn is_zero_sha(sha: &str) -> bool {
    !sha.is_empty() && sha.bytes().all(|b| b == b'0')
}

#[cfg(test)]
mod tests {
    use super::{
        CloneAuth, CloneCredential, Credential, PushDetails, ever_command, has_skip_marker,
        push_payload, read_push,
    };

    #[test]
    fn a_ever_command_is_a_whole_one_line_comment() {
        assert_eq!(ever_command("/ever preview").as_deref(), Some("preview"));
        assert_eq!(
            ever_command("  /ever   preview \n").as_deref(),
            Some("preview")
        );
        assert_eq!(
            ever_command("/ever preview now").as_deref(),
            Some("preview now")
        );
        assert_eq!(ever_command("/ever"), None, "no command");
        assert_eq!(
            ever_command("please /ever preview"),
            None,
            "not the whole body"
        );
        assert_eq!(ever_command("/ever preview\nand more"), None, "two lines");
        assert_eq!(ever_command("/everpreview"), None);
        assert_eq!(
            ever_command(&format!("/ever {}", "x".repeat(200))),
            None,
            "too long"
        );
    }

    /// Known answer: codeberg.org's Ed25519 key has the fingerprint it publishes.
    #[test]
    fn host_keys_are_read_from_their_openssh_line() {
        let codeberg = super::HostKey::from_openssh(
            "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIIVIC02vnjFyL+I4RHfvIGNtOgJMe769VTF1VR4EB3ZB codeberg",
        )
        .unwrap();
        assert_eq!(
            codeberg.fingerprint,
            "SHA256:mIlxA9k46MmM6qdJOdMnAQpzGxF4WIVVL+fj+wZbw0g"
        );
        assert!(!codeberg.key.ends_with("codeberg"), "no comment kept");
        for bad in [
            "",
            "SHA256:mIlxA9k46MmM6qdJOdMnAQpzGxF4WIVVL+fj+wZbw0g",
            "ssh-rsa AAAAB3NzaC1yc2E",
            "ssh-ed25519 not-base64!",
            // An ECDSA key presented as Ed25519.
            "ssh-ed25519 AAAAE2VjZHNhLXNoYTItbmlzdHAyNTYAAAAIbmlzdHAyNTYAAABBBL2pDxWr18SoiDJCGZ5LmxPygTlPu+cCKSkpqkvCyQzl5xmIMeKNdfdBpfbCGDPoZQghePzFZkKJNR/v9Win3Sc=",
        ] {
            assert!(super::HostKey::from_openssh(bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn credentials_never_print_their_secrets() {
        let all = [
            Credential::Token {
                value: "glpat-SECRET".into(),
                refresh: Some("rt-SECRET".into()),
                expires_at: None,
                user: Some("bot".into()),
            },
            Credential::Basic {
                user: "u".into(),
                password: "pw-SECRET".into(),
            },
            Credential::SshKey {
                private: "-----BEGIN OPENSSH PRIVATE KEY----- SECRET".into(),
                public: "ssh-ed25519 AAAA".into(),
            },
            Credential::OauthApp {
                client_id: "cid".into(),
                client_secret: "cs-SECRET".into(),
                grant: Some(super::OauthGrant {
                    access: "gto-SECRET".into(),
                    refresh: Some("gtr-SECRET".into()),
                    expires_at: None,
                }),
            },
        ];
        for c in &all {
            let printed = format!("{c:?}");
            assert!(!printed.contains("SECRET"), "{printed}");
        }
        // Known-good control: the same value is in the serialised (sealed) form.
        let sealed = serde_json::to_string(&all[0]).unwrap();
        assert!(sealed.contains("glpat-SECRET"));
        let back: Credential = serde_json::from_str(&sealed).unwrap();
        assert_eq!(back, all[0]);
        assert_eq!(back.kind(), "token");

        let lease = CloneCredential {
            url: "https://h/o/r.git".into(),
            repository: "o/r".into(),
            read_only: true,
            auth: CloneAuth::Header {
                name: "Authorization".into(),
                value: "Basic SECRET".into(),
            },
            expires_at: None,
            narrowed: true,
            submodules: Vec::new(),
        };
        let printed = format!("{lease:?}");
        assert!(
            !printed.contains("SECRET") && printed.contains("o/r"),
            "{printed}"
        );
    }

    #[test]
    fn push_details_ride_beside_the_push() {
        let push = crate::Push {
            host: "fake".into(),
            installation: "i".into(),
            owner: "o".into(),
            repo: "r".into(),
            git_ref: "refs/heads/main".into(),
            before: "a".into(),
            head_sha: "b".into(),
            files: crate::ChangedFiles::default(),
            delivery: "d".into(),
            workspace: None,
        };
        // Without details the payload is exactly the push (A-H08-1).
        let plain = push_payload(&push, &PushDetails::default()).unwrap();
        assert_eq!(plain, serde_json::to_value(&push).unwrap());
        let details = PushDetails {
            repo_id: Some("42".into()),
            head_message: Some("fix".into()),
            files_truncated: true,
        };
        let data = push_payload(&push, &details).unwrap();
        // An existing consumer reads it as a `Push`.
        let as_push: crate::Push = serde_json::from_value(data.clone()).unwrap();
        assert_eq!(as_push, push);
        assert_eq!(read_push(&data).unwrap(), (push, details));
    }

    #[test]
    fn skip_markers_are_found_in_any_case() {
        for m in [
            "fix: x [skip deploy]",
            "[Deploy Skip] docs",
            "chore [skip cd]",
            "[SKIP CI]",
            "x\n\n[ever skip]",
        ] {
            assert!(has_skip_marker(m), "{m}");
        }
        for m in ["skip deploy", "[skip]", "deploy", "[ci skip]"] {
            assert!(!has_skip_marker(m), "{m}");
        }
    }
}
