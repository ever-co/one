//! The repository reader (spec 083 / H62, the `RepoReader` slot): reads of a repository that no
//! resource is bound to yet, for the deploy flow's detection.
//!
//! - **Locate.** An address is parsed by each configured host's own parser, then the built-in
//!   one; `host:owner/name` and `owner/name` with a host are accepted too. An `http(s)` address
//!   must pass [`ever_one_outbound::public::check_url`] (no credentials in it, no private network
//!   address unless the installation itself is on loopback). Then the repository is looked up
//!   through the workspace's own connections of that host, strongest first (installation, token,
//!   basic; at most [`CONNECTIONS_TRIED`]), and at last anonymously: a public repository needs no
//!   connection (spec decision 3). A private repository nothing of the workspace can read is
//!   `None`, exactly like one that does not exist.
//! - **Reads** (branches, refs, trees, blobs) name the located repository. Its connection is loaded
//!   again on every call through [`connections::load`], which checks the workspace: another
//!   workspace's connection is never used, whatever a caller passes.
//! - **Who may use the connections.** Stored connections are used only for a principal that holds
//!   `sources:read` in the workspace (what `sources.tree` and `sources.branches` need); anyone
//!   else reads anonymously, so another plugin's permission never opens a private repository.
//! - **Addresses** carry no credentials and no query (a token in `?private_token=` is refused,
//!   so it can never be stored by a caller), and `locate` has one deadline ([`LOCATE_TIMEOUT`]).
//!
//! Host errors are mapped as everywhere in this plugin: a connection the host refuses is
//! `needs-reconnect`; an anonymous refusal is "not found, or private".

use std::time::Duration;

use async_trait::async_trait;
use ever_one_core::{Authorizer, OneError, WorkspaceId};
use ever_one_vcs_api::source::TREE_LIMIT_MAX;
use ever_one_vcs_api::{
    ANONYMOUS_CONNECTION, Credential, LocatedRepo, ReadCx, RefInfo, RepoLocator, RepoReadProvider,
    RepoRef, SourceCx, SourceRepo, TreeEntry, VcsProvider, Visibility, parse_repo_url,
};
use std::sync::Arc;

use crate::Deps;
use crate::connections::{self, host_error};
use crate::store;

/// The most workspace connections of one host [`RepoReadProvider::locate`] tries before reading
/// anonymously.
pub(crate) const CONNECTIONS_TRIED: usize = 5;

/// The longest address accepted.
const ADDRESS_MAX: usize = 512;

/// The longest `locate` may take in all (every connection tried, then the anonymous read).
pub(crate) const LOCATE_TIMEOUT: Duration = Duration::from_secs(30);

/// The permission that lets a reader use the workspace's stored connections.
const USES_CONNECTIONS: &str = "sources:read";

/// The `RepoReader` provider.
pub(crate) struct Reader(pub(crate) Deps);

/// The order connections are tried in: an installation reads the most, a password the least.
fn strength(kind: &str) -> Option<u8> {
    match kind {
        "installation" => Some(0),
        "token" => Some(1),
        "basic" => Some(2),
        _ => None,
    }
}

/// Whether the installation answers on a loopback address (development, tests): private network
/// addresses are then allowed, as for the other customer-supplied addresses of this plugin.
/// By the installation's own rule (`PublicUrl::is_loopback`): a user name in front of the host is
/// not loopback; any `127/8` address and a `.localhost` name are.
pub(crate) fn on_loopback(public_url: &ever_one_http_api::PublicUrl) -> bool {
    public_url.is_loopback()
}

/// The context of an anonymous read.
fn anonymous(workspace: WorkspaceId, base_url: Option<String>) -> SourceCx {
    let mut cx = SourceCx::new(workspace, ANONYMOUS_CONNECTION, Credential::None);
    cx.base_url = base_url;
    cx
}

/// An anonymous refusal reads as "not found, or private".
fn anonymous_error(e: OneError) -> OneError {
    match e {
        OneError::Forbidden(_) => OneError::not_found("repository (not found, or private)"),
        other => other,
    }
}

impl Reader {
    fn loopback(&self) -> bool {
        self.0.loopback
    }

    /// Checks a customer-supplied `http(s)` address: public, no credentials, no query.
    fn check_address(&self, address: &str) -> Result<(), OneError> {
        let loopback = self.loopback();
        let url = ever_one_outbound::public::check_url(address, loopback, loopback)
            .map_err(|why| OneError::invalid(format!("address-refused: {why}")))?;
        if url.query().is_some() {
            return Err(OneError::invalid(
                "address-refused: a repository address carries no query",
            ));
        }
        Ok(())
    }

    /// Whether `cx`'s principal may read through the workspace's connections.
    async fn may_use_connections(&self, cx: &ReadCx) -> bool {
        self.0
            .tenancy
            .authorize(&cx.principal, cx.workspace, USES_CONNECTIONS)
            .await
            .is_ok()
    }

    async fn require_connections(&self, cx: &ReadCx) -> Result<(), OneError> {
        if self.may_use_connections(cx).await {
            Ok(())
        } else {
            Err(OneError::forbidden(format!(
                "connection-not-allowed: reading through the workspace's connections needs `{USES_CONNECTIONS}`"
            )))
        }
    }

    /// The repository `locator` names.
    fn address(&self, locator: &RepoLocator) -> Result<RepoRef, OneError> {
        let address = locator.address.trim();
        if address.is_empty() || address.len() > ADDRESS_MAX {
            return Err(OneError::invalid(format!(
                "`address` is a repository address of 1 to {ADDRESS_MAX} characters"
            )));
        }
        if address.contains(['?', '#']) {
            return Err(OneError::invalid(
                "address-refused: a repository address carries no query or fragment",
            ));
        }
        let is_url = address.contains("://");
        if is_url {
            self.check_address(address)?;
        }
        let providers: Vec<Arc<dyn VcsProvider>> = match locator.host.as_deref() {
            Some(host) => vec![connections::provider(&self.0, host)?],
            None => self
                .0
                .vcs
                .list()
                .into_iter()
                .filter_map(|(id, _)| self.0.vcs.get(&id))
                .collect(),
        };
        // A host's own addresses (a self-managed instance knows its own).
        if is_url || address.starts_with("git@") {
            for provider in &providers {
                if let Some(found) = provider.parse_url(address) {
                    return Ok(found);
                }
            }
            if let Some((host, owner, repo)) = parse_repo_url(address)
                && locator.host.as_deref().is_none_or(|h| h == host)
            {
                return Ok(RepoRef { host, owner, repo });
            }
            return Err(OneError::invalid(
                "unknown-address: no Git host configured here recognises that address",
            ));
        }
        // `host:owner/name`, a provider id before the colon.
        if let Some((host, rest)) = address.split_once(':') {
            if locator.host.is_some() || self.0.vcs.get(host).is_none() {
                return Err(OneError::invalid(
                    "unknown-address: the host before `:` is not a Git host configured here",
                ));
            }
            return connections::repo_ref(host, rest);
        }
        match locator.host.as_deref() {
            Some(host) => connections::repo_ref(host, address),
            // A bare `owner/name`: the built-in rule (GitHub).
            None => parse_repo_url(address)
                .map(|(host, owner, repo)| RepoRef { host, owner, repo })
                .ok_or_else(|| {
                    OneError::invalid("unknown-address: name the host (`host:owner/name`)")
                }),
        }
    }

    /// The context a read of `repo` goes through: its connection, loaded and checked against the
    /// workspace and the principal's `sources:read`, or an anonymous one.
    async fn cx_for(
        &self,
        cx: &ReadCx,
        repo: &LocatedRepo,
    ) -> Result<(Arc<dyn VcsProvider>, SourceCx, bool), OneError> {
        let workspace = cx.workspace;
        if let Some(id) = &repo.connection {
            self.require_connections(cx).await?;
            let (row, provider, cx) = connections::load(&self.0, workspace, id).await?;
            if row.host != repo.repo.host {
                return Err(OneError::invalid(format!(
                    "connection-host: the connection is for `{}`, not `{}`",
                    row.host, repo.repo.host
                )));
            }
            return Ok((provider, cx, false));
        }
        if let Some(base) = &repo.base_url {
            self.check_address(base)?;
        }
        let provider = connections::provider(&self.0, &repo.repo.host)?;
        Ok((provider, anonymous(workspace, repo.base_url.clone()), true))
    }

    /// `locate` once the address is known, within the caller's deadline.
    async fn locate_in(
        &self,
        cx: &ReadCx,
        locator: &RepoLocator,
        repo: RepoRef,
        provider: Arc<dyn VcsProvider>,
    ) -> Result<Option<LocatedRepo>, OneError> {
        let workspace = cx.workspace;
        if let Some(id) = &locator.connection {
            self.require_connections(cx).await?;
            let (row, provider, scx) = connections::load(&self.0, workspace, id).await?;
            if row.host != repo.host {
                return Err(OneError::invalid(format!(
                    "connection-host: the connection is for `{}`, not `{}`",
                    row.host, repo.host
                )));
            }
            let info = provider.repo_info(&scx, &repo).await.map_err(host_error)?;
            return Ok(info.map(|info| {
                let private = info.private;
                located(&repo, Some(row.id), scx.base_url, info, visibility(private))
            }));
        }
        // A connection that fails is remembered: when nothing else finds the repository, its
        // failure is the answer (a host down is not "not found, or private").
        let mut failure: Option<OneError> = None;
        if self.may_use_connections(cx).await {
            for row in self.candidates(workspace, &repo.host).await? {
                let (row, provider, scx) =
                    match connections::load(&self.0, workspace, &row.id).await {
                        Ok(found) => found,
                        Err(e) => {
                            failure = Some(e);
                            continue;
                        }
                    };
                match provider.repo_info(&scx, &repo).await {
                    Ok(Some(info)) => {
                        let private = info.private;
                        return Ok(Some(located(
                            &repo,
                            Some(row.id),
                            scx.base_url,
                            info,
                            visibility(private),
                        )));
                    }
                    Ok(None) => {}
                    Err(e) => failure = Some(host_error(e)),
                }
            }
        }
        let anonymous_cx = anonymous(workspace, None);
        match provider.repo_info(&anonymous_cx, &repo).await {
            // Read without a credential: public, whatever the host's flag says.
            Ok(Some(info)) => Ok(Some(located(&repo, None, None, info, Visibility::Public))),
            Ok(None) | Err(OneError::Forbidden(_)) => failure.map_or(Ok(None), Err),
            Err(e) => Err(e),
        }
    }

    /// The workspace's live connections of `host` that may read repositories, strongest first.
    async fn candidates(
        &self,
        workspace: WorkspaceId,
        host: &str,
    ) -> Result<Vec<store::Connection>, OneError> {
        let mut conn = self.0.pool.acquire().await.map_err(store::pg)?;
        let mut rows: Vec<store::Connection> = store::list_connections(&mut conn, workspace)
            .await?
            .into_iter()
            .filter(|r| r.host == host && r.status == "ok" && strength(&r.kind).is_some())
            .collect();
        rows.sort_by_key(|r| strength(&r.kind));
        rows.truncate(CONNECTIONS_TRIED);
        Ok(rows)
    }
}

fn located(
    repo: &RepoRef,
    connection: Option<String>,
    base_url: Option<String>,
    info: SourceRepo,
    visibility: Visibility,
) -> LocatedRepo {
    LocatedRepo {
        repo: RepoRef {
            host: repo.host.clone(),
            owner: info.owner,
            repo: info.name,
        },
        connection,
        visibility,
        default_branch: info.default_branch,
        base_url,
        external_id: info.external_id,
        html_url: info.html_url,
    }
}

fn visibility(private: bool) -> Visibility {
    if private {
        Visibility::Private
    } else {
        Visibility::Public
    }
}

#[async_trait]
impl RepoReadProvider for Reader {
    async fn locate(
        &self,
        cx: &ReadCx,
        locator: &RepoLocator,
    ) -> Result<Option<LocatedRepo>, OneError> {
        let repo = self.address(locator)?;
        let provider = connections::provider(&self.0, &repo.host)?;
        tokio::time::timeout(LOCATE_TIMEOUT, self.locate_in(cx, locator, repo, provider))
            .await
            .map_err(|_| OneError::Upstream {
                service: "git host".into(),
                message: format!(
                    "locating the repository took longer than {} s",
                    LOCATE_TIMEOUT.as_secs()
                ),
            })?
    }

    async fn branches(&self, cx: &ReadCx, repo: &LocatedRepo) -> Result<Vec<RefInfo>, OneError> {
        let (provider, scx, anon) = self.cx_for(cx, repo).await?;
        provider
            .source_branches(&scx, &repo.repo)
            .await
            .map_err(|e| {
                if anon {
                    anonymous_error(e)
                } else {
                    host_error(e)
                }
            })
    }

    async fn resolve_ref(
        &self,
        cx: &ReadCx,
        repo: &LocatedRepo,
        git_ref: &str,
    ) -> Result<Option<String>, OneError> {
        let (provider, scx, anon) = self.cx_for(cx, repo).await?;
        provider
            .resolve_ref(&scx, &repo.repo, git_ref)
            .await
            .map_err(|e| {
                if anon {
                    anonymous_error(e)
                } else {
                    host_error(e)
                }
            })
    }

    async fn tree(
        &self,
        cx: &ReadCx,
        repo: &LocatedRepo,
        commit: &str,
        path: &str,
        limit: usize,
    ) -> Result<Vec<TreeEntry>, OneError> {
        let (provider, scx, anon) = self.cx_for(cx, repo).await?;
        provider
            .list_tree(&scx, &repo.repo, commit, path, limit.min(TREE_LIMIT_MAX))
            .await
            .map_err(|e| {
                if anon {
                    anonymous_error(e)
                } else {
                    host_error(e)
                }
            })
    }

    async fn blob(
        &self,
        cx: &ReadCx,
        repo: &LocatedRepo,
        commit: &str,
        path: &str,
        max_bytes: u64,
    ) -> Result<Option<Vec<u8>>, OneError> {
        let (provider, scx, anon) = self.cx_for(cx, repo).await?;
        provider
            .read_blob(&scx, &repo.repo, commit, path, max_bytes)
            .await
            .map_err(|e| {
                if anon {
                    anonymous_error(e)
                } else {
                    host_error(e)
                }
            })
    }

    async fn search_public(
        &self,
        cx: &ReadCx,
        host: &str,
        query: &str,
        page: u32,
    ) -> Result<Vec<SourceRepo>, OneError> {
        let query = query.trim();
        if query.is_empty() || query.chars().count() > 100 {
            return Err(OneError::invalid("`query` is 1 to 100 characters"));
        }
        let provider = connections::provider(&self.0, host)?;
        provider
            .search_public(&anonymous(cx.workspace, None), query, page.clamp(1, 100))
            .await
            .map_err(anonymous_error)
    }
}

#[cfg(test)]
mod tests {
    use super::{on_loopback, strength};

    fn is_loopback(public_url: &str) -> bool {
        on_loopback(&ever_one_http_api::PublicUrl(public_url.into()))
    }

    #[test]
    fn loopback_installations_are_recognised() {
        for yes in [
            "http://localhost:8970",
            "http://127.0.0.1:3000/",
            "http://[::1]:8080",
            "https://localhost",
            "http://127.0.0.2:3000",
            "http://one.localhost:8970",
        ] {
            assert!(is_loopback(yes), "{yes}");
        }
        for no in [
            "https://one-app.ever.co",
            "https://localhost.example.com",
            "http://10.0.0.1",
            "http://admin@localhost:8970",
            "http://localhost:80@evil.example.com",
        ] {
            assert!(!is_loopback(no), "{no}");
        }
    }

    #[test]
    fn connections_are_tried_strongest_first_and_public_ones_are_not_tried() {
        let mut kinds = ["basic", "none", "token", "installation"];
        kinds.sort_by_key(|k| strength(k).unwrap_or(u8::MAX));
        assert_eq!(kinds, ["installation", "token", "basic", "none"]);
        assert_eq!(
            strength("none"),
            None,
            "anonymous is the last resort, read once"
        );
    }
}
