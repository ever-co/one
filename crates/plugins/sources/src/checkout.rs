//! Checkout leases (spec 029 / H08 decisions 16 and 17, the `SourceCheckout` slot): what a
//! builder checks out for a resource at a commit, with a clone credential minted for that one
//! checkout — one repository, read-only, at most 60 minutes. The credential is handed to the
//! caller and never stored here (not in `p_sources`, not in an event, not in an audit row).
//!
//! With `clone.submodules: recursive` the credential also opens the private submodules that
//! `.gitmodules` names at that commit **in the same connection**; one the connection cannot see
//! is refused by name before anything is minted. Public submodules need no credential, and
//! submodules on another host are not covered (they need their own connection or deploy key).

use async_trait::async_trait;
use ever_one_core::{OneError, WorkspaceId};
use ever_one_vcs_api::source::CLONE_TTL_MAX;
use ever_one_vcs_api::{
    BuildSource, CheckoutProvider, CheckoutSpec, CommitStatus, HeadResolver as _, RepoRef,
    SourceCx, Submodules, VcsProvider,
};
use serde_json::Value;

use crate::Deps;
use crate::bindings::{CloneOptions, git_source};
use crate::connections;
use crate::provision;
use crate::resolver::Resolver;
use crate::store;

/// `.gitmodules` is small; anything larger is not one.
const GITMODULES_MAX: u64 = 256 * 1024;
/// At most this many submodules ride on one clone credential.
const SUBMODULES_MAX: usize = 50;

/// The `SourceCheckout` provider.
pub(crate) struct Checkout(pub(crate) Deps);

/// `.gitmodules` → `(path, url)` of every submodule that names both.
pub(crate) fn parse_gitmodules(text: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut current: Option<(Option<String>, Option<String>)> = None;
    let mut flush = |section: Option<(Option<String>, Option<String>)>| {
        if let Some((Some(path), Some(url))) = section {
            out.push((path, url));
        }
    };
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if line.starts_with('[') {
            flush(current.take());
            if line.starts_with("[submodule") {
                current = Some((None, None));
            }
            continue;
        }
        let (Some(section), Some((key, value))) = (current.as_mut(), line.split_once('=')) else {
            continue;
        };
        let value = value.trim().trim_matches('"').to_owned();
        match key.trim() {
            "path" => section.0 = Some(value),
            "url" => section.1 = Some(value),
            _ => {}
        }
    }
    flush(current.take());
    out
}

/// The repository a submodule URL names on the parent's own host; `None` for another host (or a
/// URL that is not a repository address). `own_url` is the host's own URL parser (a self-managed
/// instance has its own address).
fn submodule_repo(
    own_url: &dyn Fn(&str) -> Option<RepoRef>,
    parent: &RepoRef,
    url: &str,
) -> Option<RepoRef> {
    let url = url.trim();
    if url.starts_with("./") || url.starts_with("../") {
        // Git resolves a relative URL against the parent repository's own.
        let mut segments: Vec<&str> = parent
            .owner
            .split('/')
            .chain(std::iter::once(parent.repo.as_str()))
            .collect();
        for part in url.trim_end_matches('/').split('/') {
            match part {
                "." | "" => {}
                ".." => {
                    segments.pop()?;
                }
                other => segments.push(other),
            }
        }
        let (name, owner) = segments.split_last()?;
        if owner.is_empty() {
            return None;
        }
        return Some(RepoRef {
            host: parent.host.clone(),
            owner: owner.join("/"),
            repo: name.strip_suffix(".git").unwrap_or(name).to_owned(),
        });
    }
    if let Some(repo) = own_url(url) {
        return (repo.host == parent.host).then_some(repo);
    }
    let (host, owner, repo) = ever_one_vcs_api::parse_repo_url(url)?;
    (host == parent.host).then_some(RepoRef { host, owner, repo })
}

/// The private submodules of `repo` at `commit` that live in the same connection. A submodule
/// the connection cannot see is refused by name.
async fn submodules_of(
    provider: &dyn VcsProvider,
    cx: &SourceCx,
    repo: &RepoRef,
    commit: &str,
) -> Result<Vec<RepoRef>, OneError> {
    let listed = provider
        .read_blob(cx, repo, commit, ".gitmodules", GITMODULES_MAX)
        .await
        .map_err(connections::host_error)?;
    let Some(text) = listed.and_then(|bytes| String::from_utf8(bytes).ok()) else {
        return Ok(Vec::new());
    };
    let mut out: Vec<RepoRef> = Vec::new();
    for (path, url) in parse_gitmodules(&text) {
        let Some(sub) = submodule_repo(&|u| provider.parse_url(u), repo, &url) else {
            // Another host: not covered by this connection's credential.
            continue;
        };
        if out.contains(&sub) || sub.full_name().eq_ignore_ascii_case(&repo.full_name()) {
            continue;
        }
        match provider.repo_info(cx, &sub).await {
            // Public: any clone reads it.
            Ok(Some(info)) if !info.private => {}
            Ok(Some(_)) => out.push(sub),
            Ok(None) => {
                return Err(OneError::invalid(format!(
                    "submodule-outside-connection: `{path}` ({}) is not visible to this resource's connection; add it to the connection (the app installation, the token's access) or remove the submodule",
                    sub.full_name()
                )));
            }
            Err(e) => return Err(connections::host_error(e)),
        }
        if out.len() > SUBMODULES_MAX {
            return Err(OneError::invalid(format!(
                "too-many-submodules: more than {SUBMODULES_MAX} private submodules"
            )));
        }
    }
    Ok(out)
}

#[async_trait]
impl CheckoutProvider for Checkout {
    async fn checkout(
        &self,
        workspace: WorkspaceId,
        resource_id: &str,
        commit: Option<&str>,
    ) -> Result<CheckoutSpec, OneError> {
        let binding = {
            let mut conn = self.0.pool.acquire().await.map_err(store::pg)?;
            store::binding_by_resource(&mut conn, Some(workspace), resource_id)
                .await?
                .ok_or_else(|| OneError::not_found("a Git source for this resource"))?
        };
        if binding.health == "unavailable" {
            return Err(OneError::Conflict(format!(
                "source-unavailable: {}",
                binding
                    .health_reason
                    .as_deref()
                    .unwrap_or("the connection cannot read the repository")
            )));
        }
        let heads = Resolver(self.0.clone());
        let resolved = match commit {
            Some(c) => heads.commit(workspace, resource_id, c).await?,
            None => heads.head(workspace, resource_id).await?,
        };
        // The clone options and overlays are the spec's (the binding indexes only what routing
        // needs).
        let (options, overlays) = match self.0.specs.get(resource_id).await? {
            Some(s) if s.workspace == workspace => git_source(&s.spec)
                .ok()
                .flatten()
                .map(|g| (g.clone, g.overlays))
                .unwrap_or_default(),
            _ => (CloneOptions::default(), Vec::new()),
        };
        let (_, provider, mut cx) =
            connections::load(&self.0, workspace, &binding.connection_id).await?;
        // The credential provisioned for this one repository (a deploy token), when there is one.
        cx.repo_credential = provision::repo_credential(
            &self.0,
            &binding.connection_id,
            &binding.repo_owner,
            &binding.repo_name,
        )
        .await?;
        let repo = RepoRef {
            host: binding.host.clone(),
            owner: binding.repo_owner.clone(),
            repo: binding.repo_name.clone(),
        };
        let recursive = options.submodules.as_deref() == Some("recursive");
        let submodules = if recursive {
            submodules_of(provider.as_ref(), &cx, &repo, &resolved.commit).await?
        } else {
            Vec::new()
        };
        let credential = provider
            .clone_credential_with(&cx, &repo, &submodules, CLONE_TTL_MAX)
            .await
            .map_err(|e| match e {
                OneError::NotConfigured(_) if !submodules.is_empty() => OneError::invalid(format!(
                    "submodules-unsupported: {} cannot open private submodules with a clone credential; give each its own connection",
                    binding.host
                )),
                other => connections::host_error(other),
            })?;
        // Decision 17 is checked here too: a host that minted more than this checkout asked for,
        // or a writable credential, is refused rather than handed to a builder.
        let asked: Vec<String> = submodules.iter().map(RepoRef::full_name).collect();
        let wider = credential
            .submodules
            .iter()
            .any(|s| !asked.iter().any(|a| a.eq_ignore_ascii_case(s)));
        if !credential
            .repository
            .eq_ignore_ascii_case(&repo.full_name())
            || !credential.read_only
            || wider
        {
            return Err(OneError::internal(
                "the Git host minted a clone credential wider than this checkout's read-only repositories",
            ));
        }
        Ok(CheckoutSpec {
            resource_id: resource_id.to_owned(),
            git_ref: resolved.git_ref,
            commit: resolved.commit,
            depth: options.depth.unwrap_or(1),
            submodules: if recursive {
                Submodules::Recursive
            } else {
                Submodules::None
            },
            lfs: options.lfs,
            keep_git_dir: options.keep_git_dir,
            root_dir: binding.root_dir,
            credential,
            overlays,
        })
    }

    async fn read_file(
        &self,
        workspace: WorkspaceId,
        resource_id: &str,
        commit: &str,
        path: &str,
        max_bytes: u64,
    ) -> Result<Option<Vec<u8>>, OneError> {
        let binding = {
            let mut conn = self.0.pool.acquire().await.map_err(store::pg)?;
            store::binding_by_resource(&mut conn, Some(workspace), resource_id)
                .await?
                .ok_or_else(|| OneError::not_found("a Git source for this resource"))?
        };
        let (_, provider, mut cx) =
            connections::load(&self.0, workspace, &binding.connection_id).await?;
        cx.repo_credential = provision::repo_credential(
            &self.0,
            &binding.connection_id,
            &binding.repo_owner,
            &binding.repo_name,
        )
        .await?;
        let repo = RepoRef {
            host: binding.host.clone(),
            owner: binding.repo_owner.clone(),
            repo: binding.repo_name.clone(),
        };
        provider
            .read_blob(&cx, &repo, commit, path, max_bytes)
            .await
            .map_err(connections::host_error)
    }

    async fn set_commit_status(
        &self,
        workspace: WorkspaceId,
        resource_id: &str,
        commit: &str,
        status: &CommitStatus,
    ) -> Result<(), OneError> {
        let binding = {
            let mut conn = self.0.pool.acquire().await.map_err(store::pg)?;
            store::binding_by_resource(&mut conn, Some(workspace), resource_id)
                .await?
                .ok_or_else(|| OneError::not_found("a Git source for this resource"))?
        };
        let (_, provider, cx) =
            connections::load(&self.0, workspace, &binding.connection_id).await?;
        let repo = RepoRef {
            host: binding.host,
            owner: binding.repo_owner,
            repo: binding.repo_name,
        };
        provider
            .set_commit_status(&cx, &repo, commit, status)
            .await
            .map_err(connections::host_error)
    }

    async fn build_source(
        &self,
        workspace: WorkspaceId,
        resource_id: &str,
        commit: Option<&str>,
    ) -> Result<BuildSource, OneError> {
        let snapshot = self
            .0
            .specs
            .get(resource_id)
            .await?
            .filter(|s| s.workspace == workspace && !s.deleted)
            .ok_or_else(|| OneError::not_found("a resource of this workspace"))?;
        let block = snapshot.spec.get(ever_one_resources_api::source::FIELD);
        match block.and_then(|b| b.get("kind")).and_then(Value::as_str) {
            Some("git") => self
                .checkout(workspace, resource_id, commit)
                .await
                .map(BuildSource::Git),
            Some("upload") => {
                let upload = crate::uploads::upload_of(&snapshot.spec).ok_or_else(|| {
                    OneError::invalid("no-build-source: the upload source names no upload")
                })?;
                crate::uploads::build_source(&self.0, workspace, resource_id, upload)
                    .await
                    .map(BuildSource::Upload)
            }
            Some("inline") => Ok(BuildSource::Inline(crate::inline::source(
                resource_id,
                block.unwrap_or(&Value::Null),
            ))),
            Some(other) => Err(OneError::invalid(format!(
                "no-build-source: a `{other}` source has nothing to build"
            ))),
            None => Err(OneError::invalid(
                "no-build-source: the resource names no source",
            )),
        }
    }

    async fn upload_url(
        &self,
        workspace: WorkspaceId,
        source: &ever_one_vcs_api::UploadSource,
    ) -> Result<String, OneError> {
        crate::uploads::lease::issue(&self.0, workspace, source).await
    }

    async fn upload_to_file(
        &self,
        workspace: WorkspaceId,
        upload_id: &str,
        target: &std::path::Path,
    ) -> Result<u64, OneError> {
        crate::uploads::to_file(&self.0, workspace, upload_id, target).await
    }
}

#[cfg(test)]
mod tests {
    use ever_one_vcs_api::RepoRef;

    use super::{parse_gitmodules, submodule_repo};

    #[test]
    fn gitmodules_list_paths_and_urls() {
        let text = "# vendored\n[submodule \"libs/ui\"]\n\tpath = libs/ui\n\turl = ../ui.git\n\tbranch = main\n\n[core]\n\tx = y\n[submodule \"docs\"]\n  url=https://github.com/acme/docs\n  path = \"docs\"\n[submodule \"broken\"]\n\tpath = broken\n";
        assert_eq!(
            parse_gitmodules(text),
            [
                ("libs/ui".to_owned(), "../ui.git".to_owned()),
                ("docs".to_owned(), "https://github.com/acme/docs".to_owned()),
            ]
        );
        assert!(parse_gitmodules("").is_empty());
    }

    #[test]
    fn submodule_urls_resolve_on_the_parents_host_only() {
        let parent = |host: &str, owner: &str| RepoRef {
            host: host.into(),
            owner: owner.into(),
            repo: "app".into(),
        };
        let at = |host: &str, owner: &str, url: &str| {
            // A host that recognises no URL of its own: the built-in parser decides.
            submodule_repo(&|_| None, &parent(host, owner), url).map(|r| r.full_name())
        };
        assert_eq!(
            at("github", "acme", "../ui.git").as_deref(),
            Some("acme/ui")
        );
        assert_eq!(
            at("github", "acme", "../../other/lib").as_deref(),
            Some("other/lib")
        );
        assert_eq!(
            at("gitlab", "acme/platform", "../ui").as_deref(),
            Some("acme/platform/ui")
        );
        assert_eq!(
            at("gitlab", "acme/platform", "./nested.git").as_deref(),
            Some("acme/platform/app/nested")
        );
        assert_eq!(
            at("github", "acme", "https://github.com/acme/docs.git").as_deref(),
            Some("acme/docs")
        );
        assert_eq!(
            at("github", "acme", "git@github.com:else/where.git").as_deref(),
            Some("else/where")
        );
        // Another host, or nothing a repository address: not this connection's.
        assert_eq!(
            at("github", "acme", "https://gitlab.com/acme/docs.git"),
            None
        );
        assert_eq!(
            at("github", "acme", "https://example.com/acme/docs.git"),
            None
        );
        assert_eq!(at("github", "acme", "../../../../x"), None);
    }
}
