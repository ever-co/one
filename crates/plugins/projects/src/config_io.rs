//! Config files other plugins read and write through the `project-registry` seam: the workspace
//! `ever.yml`, a project's registry entry, and the project data repo's own `ever.yml` — always as
//! the person, always read-merge (R8, R56).

use ever_one_core::{AccountId, OneError, WorkspaceId};
use ever_one_project_registry_api::{ConfigFile, ConfigWrite, ProjectRef};
use ever_one_registry::Node;
use ever_one_vcs_api::RepoRef;
use serde_json::Value;

use crate::Deps;
use crate::registry_io::{self, Target};
use crate::store;

/// The data repo's config file.
const PROJECT_CONFIG: &str = "ever.yml";

/// Where a config file lives, or why it cannot be reached now.
enum Located {
    At(Target, String),
    Deferred(&'static str),
}

async fn person_target(
    deps: &Deps,
    provider: &str,
    actor: AccountId,
    repo: RepoRef,
    branch: String,
) -> Result<Option<Target>, OneError> {
    let Some(host) = deps.vcs.get(provider) else {
        return Ok(None);
    };
    let Some(token) = host.user_token(actor).await? else {
        return Ok(None);
    };
    Ok(Some(Target {
        provider: host,
        token,
        repo,
        branch,
    }))
}

async fn locate(
    deps: &Deps,
    workspace: WorkspaceId,
    project: Option<&ProjectRef>,
    file: ConfigFile,
    actor: AccountId,
) -> Result<Located, OneError> {
    match file {
        ConfigFile::Workspace | ConfigFile::ProjectEntry => {
            let mut conn = deps.pool.acquire().await.map_err(store::pg)?;
            let Some(reg) = store::registry(&mut conn, workspace).await? else {
                return Ok(Located::Deferred("not-provisioned"));
            };
            let path = if file == ConfigFile::Workspace {
                ever_one_registry::WORKSPACE_FILE.to_owned()
            } else {
                let project =
                    project.ok_or_else(|| OneError::invalid("a project entry needs a project"))?;
                let row = store::by_id(&mut conn, &project.id)
                    .await?
                    .filter(|p| p.workspace_id == workspace.to_string())
                    .ok_or_else(|| OneError::not_found("project"))?;
                if !row.registry_committed {
                    return Ok(Located::Deferred("entry-missing"));
                }
                row.registry_path
            };
            drop(conn);
            let repo = RepoRef {
                host: reg.provider.clone(),
                owner: reg.owner,
                repo: reg.repo,
            };
            Ok(
                match person_target(deps, &reg.provider, actor, repo, reg.branch).await? {
                    Some(t) => Located::At(t, path),
                    None => Located::Deferred("no-token"),
                },
            )
        }
        ConfigFile::ProjectConfig => {
            let project =
                project.ok_or_else(|| OneError::invalid("a project config needs a project"))?;
            if project.workspace != workspace {
                return Err(OneError::not_found("project"));
            }
            let repo = RepoRef {
                host: project.provider.clone(),
                owner: project.owner.clone(),
                repo: project.repo.clone(),
            };
            Ok(
                match person_target(deps, &project.provider, actor, repo, project.branch.clone())
                    .await?
                {
                    Some(t) => Located::At(t, PROJECT_CONFIG.to_owned()),
                    None => Located::Deferred("no-token"),
                },
            )
        }
    }
}

pub(crate) async fn read(
    deps: &Deps,
    workspace: WorkspaceId,
    project: Option<&ProjectRef>,
    file: ConfigFile,
    actor: AccountId,
) -> Result<Option<Value>, OneError> {
    let Located::At(t, path) = locate(deps, workspace, project, file, actor).await? else {
        return Ok(None);
    };
    let Some(found) = t
        .provider
        .read_file(&t.token, &t.repo, &path, &t.branch)
        .await?
    else {
        return Ok(None);
    };
    let node = Node::parse(&found.content).map_err(|e| OneError::invalid(format!("{path} {e}")))?;
    Ok(Some(node.to_json()))
}

pub(crate) async fn patch(
    deps: &Deps,
    workspace: WorkspaceId,
    project: Option<&ProjectRef>,
    file: ConfigFile,
    actor: AccountId,
    changes: &Value,
) -> Result<ConfigWrite, OneError> {
    if !changes.is_object() {
        return Err(OneError::invalid("a config patch is an object"));
    }
    let (t, path) = match locate(deps, workspace, project, file, actor).await? {
        Located::At(t, path) => (t, path),
        Located::Deferred(reason) => {
            return Ok(ConfigWrite::Deferred {
                reason: reason.to_owned(),
            });
        }
    };
    let scope = if file == ConfigFile::ProjectConfig {
        "ever"
    } else {
        "registry"
    };
    // A project entry is only ever patched, never created here (that is `projects`' own job).
    let create = (file != ConfigFile::ProjectEntry).then(Node::map);
    match registry_io::merge_file_as(&t, &path, &Node::from_json(changes), create.as_ref(), scope)
        .await?
    {
        Some(sha) => Ok(ConfigWrite::Committed { sha }),
        None => Ok(ConfigWrite::Unchanged),
    }
}
