//! The pre-flight checks `sources` owns (spec 083 / H62 plan §3): whether the person can read the
//! repository a deploy names, and whether its ref exists. Both read as the person who asks (the
//! workspace's connections only with `sources:read`, else anonymously), through the same reader
//! the deploy flow's detection uses.

use async_trait::async_trait;
use ever_one_core::OneError;
use ever_one_preflight_api::{Finding, Next, PreflightCheck, PreflightInput, SourceFacts};
use ever_one_vcs_api::{LocatedRepo, ReadCx, RepoLocator, RepoReadProvider};

use crate::Deps;
use crate::reader::Reader;

/// The repository a check reads, when the input names one (not an image).
fn repository(input: &PreflightInput) -> Option<(&SourceFacts, &str, &str)> {
    let source = input.source.as_ref()?;
    if source.image.is_some() {
        return None;
    }
    Some((source, source.host.as_deref()?, source.repo.as_deref()?))
}

fn read_cx(input: &PreflightInput) -> ReadCx {
    ReadCx {
        workspace: input.workspace,
        principal: input.principal.clone(),
    }
}

/// Locates the repository; `Ok(None)` when nobody the person may use can read it.
async fn locate(
    deps: &Deps,
    input: &PreflightInput,
    source: &SourceFacts,
    host: &str,
    repo: &str,
) -> Result<Option<LocatedRepo>, OneError> {
    Reader(deps.clone())
        .locate(
            &read_cx(input),
            &RepoLocator {
                address: format!("{host}:{repo}"),
                host: None,
                connection: source.connection.clone(),
            },
        )
        .await
}

/// `source.access`.
pub(crate) struct Access(pub(crate) Deps);

#[async_trait]
impl PreflightCheck for Access {
    fn id(&self) -> &'static str {
        "source.access"
    }

    fn applies(&self, input: &PreflightInput) -> bool {
        repository(input).is_some()
    }

    async fn check(&self, input: &PreflightInput) -> Result<Vec<Finding>, OneError> {
        let Some((source, host, repo)) = repository(input) else {
            return Ok(Vec::new());
        };
        let id = self.id();
        Ok(match locate(&self.0, input, source, host, repo).await {
            Ok(Some(_)) => Vec::new(),
            Ok(None) => vec![
                Finding::blocker(
                    id,
                    "source.private",
                    repo,
                    "Not found, or private: connect the Git host that holds it.",
                )
                .with_next(Next::ConnectGit),
            ],
            Err(OneError::Conflict(why)) if why.starts_with("needs-reconnect") => vec![
                Finding::blocker(
                    id,
                    "source.connection_broken",
                    repo,
                    "The host refused the workspace's connection: reconnect it.",
                )
                .with_next(Next::ConnectGit),
            ],
            Err(OneError::Forbidden(_)) => vec![
                Finding::blocker(
                    id,
                    "source.connection_not_allowed",
                    repo,
                    "Reading through the workspace's connections needs `sources:read`: ask an owner, or deploy a public repository.",
                )
                .with_next(Next::ConnectGit),
            ],
            Err(OneError::TooMany(_)) => vec![
                Finding::warning(
                    id,
                    "source.rate_limited",
                    host,
                    "The host limits anonymous reads: connect your account to read without the limit.",
                )
                .with_next(Next::ConnectGit),
            ],
            Err(e) => return Err(e),
        })
    }
}

/// `source.ref`.
pub(crate) struct Ref(pub(crate) Deps);

#[async_trait]
impl PreflightCheck for Ref {
    fn id(&self) -> &'static str {
        "source.ref"
    }

    fn applies(&self, input: &PreflightInput) -> bool {
        repository(input).is_some_and(|(s, _, _)| s.git_ref.is_some())
    }

    async fn check(&self, input: &PreflightInput) -> Result<Vec<Finding>, OneError> {
        let Some((source, host, repo)) = repository(input) else {
            return Ok(Vec::new());
        };
        let Some(git_ref) = source.git_ref.as_deref() else {
            return Ok(Vec::new());
        };
        // A repository nobody may read is `source.access`'s finding, not this one's.
        let Ok(Some(located)) = locate(&self.0, input, source, host, repo).await else {
            return Ok(Vec::new());
        };
        let reader = Reader(self.0.clone());
        let rcx = read_cx(input);
        let Some(commit) = reader.resolve_ref(&rcx, &located, git_ref).await? else {
            return Ok(vec![Finding::blocker(
                self.id(),
                "source.ref_missing",
                git_ref,
                "The repository has no such branch, tag or commit: pick one of its branches.",
            )]);
        };
        let tree = reader.tree(&rcx, &located, &commit, "", 1).await;
        Ok(match tree {
            Ok(entries) if entries.is_empty() => vec![Finding::blocker(
                self.id(),
                "source.empty",
                git_ref,
                "There is nothing at this ref: push some code first.",
            )],
            // A host without a file API cannot say; the detection says `detect.no_file_api`.
            Ok(_) | Err(OneError::NotConfigured(_)) => Vec::new(),
            Err(e) => return Err(e),
        })
    }
}
