//! The repository writer (spec 028 / H07, the `RepoWriter` slot): a `GitOps` target reads its
//! repository and proposes changes to it through one named workspace connection.
//!
//! The connection is loaded again on every call through [`connections::load`], which checks it
//! belongs to the workspace, and must be of the repository's host. The credential never leaves
//! this plugin: the caller names the connection, the provider does the call.

use std::sync::Arc;

use async_trait::async_trait;
use ever_one_core::OneError;
use ever_one_vcs_api::{
    ChangeRequest, ChangeRequestState, FileChange, RepoRef, RepoWriteProvider, SourceCx, TreeEntry,
    VcsProvider, WriteCx,
};

use crate::Deps;
use crate::connections::{self, host_error};

/// The `RepoWriter` provider.
pub(crate) struct Writer(pub(crate) Deps);

impl Writer {
    /// The provider and context of `cx`'s connection, for a repository of its host.
    async fn through(
        &self,
        cx: &WriteCx,
        repo: &RepoRef,
    ) -> Result<(Arc<dyn VcsProvider>, SourceCx), OneError> {
        let (row, provider, scx) = connections::load(&self.0, cx.workspace, &cx.connection).await?;
        if row.host != repo.host {
            return Err(OneError::invalid(format!(
                "connection-host: the connection is for `{}`, not `{}`",
                row.host, repo.host
            )));
        }
        Ok((provider, scx))
    }
}

#[async_trait]
impl RepoWriteProvider for Writer {
    async fn default_branch(
        &self,
        cx: &WriteCx,
        repo: &RepoRef,
    ) -> Result<Option<String>, OneError> {
        let (provider, scx) = self.through(cx, repo).await?;
        Ok(provider
            .repo_info(&scx, repo)
            .await
            .map_err(host_error)?
            .map(|info| info.default_branch))
    }

    async fn resolve_ref(
        &self,
        cx: &WriteCx,
        repo: &RepoRef,
        git_ref: &str,
    ) -> Result<Option<String>, OneError> {
        let (provider, scx) = self.through(cx, repo).await?;
        provider
            .resolve_ref(&scx, repo, git_ref)
            .await
            .map_err(host_error)
    }

    async fn tree(
        &self,
        cx: &WriteCx,
        repo: &RepoRef,
        commit: &str,
        path: &str,
        limit: usize,
    ) -> Result<Vec<TreeEntry>, OneError> {
        let (provider, scx) = self.through(cx, repo).await?;
        provider
            .list_tree(&scx, repo, commit, path, limit)
            .await
            .map_err(host_error)
    }

    async fn blob(
        &self,
        cx: &WriteCx,
        repo: &RepoRef,
        commit: &str,
        path: &str,
        max_bytes: u64,
    ) -> Result<Option<Vec<u8>>, OneError> {
        let (provider, scx) = self.through(cx, repo).await?;
        provider
            .read_blob(&scx, repo, commit, path, max_bytes)
            .await
            .map_err(host_error)
    }

    async fn create_branch(
        &self,
        cx: &WriteCx,
        repo: &RepoRef,
        name: &str,
        from_sha: &str,
    ) -> Result<(), OneError> {
        let (provider, scx) = self.through(cx, repo).await?;
        provider
            .create_branch(&scx, repo, name, from_sha)
            .await
            .map_err(host_error)
    }

    async fn commit_files(
        &self,
        cx: &WriteCx,
        repo: &RepoRef,
        branch: &str,
        parent_sha: &str,
        files: &[FileChange],
        message: &str,
    ) -> Result<String, OneError> {
        let (provider, scx) = self.through(cx, repo).await?;
        provider
            .commit_files(&scx, repo, branch, parent_sha, files, message)
            .await
            .map_err(host_error)
    }

    async fn open_change_request(
        &self,
        cx: &WriteCx,
        repo: &RepoRef,
        head: &str,
        base: &str,
        title: &str,
        body: &str,
    ) -> Result<ChangeRequest, OneError> {
        let (provider, scx) = self.through(cx, repo).await?;
        provider
            .open_change_request(&scx, repo, head, base, title, body)
            .await
            .map_err(host_error)
    }

    async fn change_request(
        &self,
        cx: &WriteCx,
        repo: &RepoRef,
        number: u64,
    ) -> Result<Option<ChangeRequestState>, OneError> {
        let (provider, scx) = self.through(cx, repo).await?;
        provider
            .change_request(&scx, repo, number)
            .await
            .map_err(host_error)
    }

    async fn close_change_request(
        &self,
        cx: &WriteCx,
        repo: &RepoRef,
        number: u64,
        comment: &str,
    ) -> Result<(), OneError> {
        let (provider, scx) = self.through(cx, repo).await?;
        provider
            .close_change_request(&scx, repo, number, comment)
            .await
            .map_err(host_error)
    }

    async fn merge_change_request(
        &self,
        cx: &WriteCx,
        repo: &RepoRef,
        number: u64,
    ) -> Result<String, OneError> {
        let (provider, scx) = self.through(cx, repo).await?;
        provider
            .merge_change_request(&scx, repo, number)
            .await
            .map_err(host_error)
    }
}
