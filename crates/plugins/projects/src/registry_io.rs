//! Writes to the team's `ever-workspace` repo, as the person (R56), read-merge (R8), never
//! overwriting a concurrent change (R43 `registry-conflict`).

use std::sync::Arc;

use ever_one_core::{AccountId, OneError, WorkspaceId};
use ever_one_registry::Node;
use ever_one_vcs_api::{RepoRef, VcsProvider};

use crate::Deps;
use crate::store::{self, Registry};

/// A resolved registry: where it is and the person's token for it.
pub(crate) struct Target {
    pub(crate) provider: Arc<dyn VcsProvider>,
    pub(crate) token: String,
    pub(crate) repo: RepoRef,
    pub(crate) branch: String,
}

/// The person's token for `provider`, or the typed `<host>-not-connected` error (R43).
pub(crate) async fn token_for(
    deps: &Deps,
    provider: &str,
    account: AccountId,
) -> Result<(Arc<dyn VcsProvider>, String), OneError> {
    let host = deps.vcs.get(provider).ok_or_else(|| {
        OneError::invalid(format!(
            "host-unsupported: `{provider}` is not configured here"
        ))
    })?;
    let token = host.user_token(account).await?.ok_or_else(|| {
        OneError::invalid(format!(
            "{provider}-not-connected: connect {} in your account settings first",
            host.label()
        ))
    })?;
    Ok((host, token))
}

/// The workspace's registry target, `None` when no registry repo is connected.
pub(crate) async fn target(
    deps: &Deps,
    workspace: WorkspaceId,
    account: AccountId,
) -> Result<Option<Target>, OneError> {
    let mut conn = deps.pool.acquire().await.map_err(store::pg)?;
    let Some(reg) = store::registry(&mut conn, workspace).await? else {
        return Ok(None);
    };
    drop(conn);
    let (provider, token) = token_for(deps, &reg.provider, account).await?;
    Ok(Some(Target {
        provider,
        token,
        repo: RepoRef {
            host: reg.provider,
            owner: reg.owner,
            repo: reg.repo,
        },
        branch: reg.branch,
    }))
}

/// Read-merge-commit one file: read it, deep-merge `patch` (or start from `create` when absent),
/// commit with the blob sha read. A concurrent change is retried once, then reported as
/// `registry-conflict` — never overwritten. Returns the commit sha (`None` when nothing changed).
pub(crate) async fn merge_file(
    t: &Target,
    path: &str,
    changes: &Node,
    create: Option<&Node>,
) -> Result<Option<String>, OneError> {
    merge_file_as(t, path, changes, create, "registry").await
}

/// [`merge_file`] with the commit scope (`registry` for the registry repo, `ever` for a data repo),
/// and a missing file with no `create` reported as not found instead of created.
pub(crate) async fn merge_file_as(
    t: &Target,
    path: &str,
    changes: &Node,
    create: Option<&Node>,
    scope: &str,
) -> Result<Option<String>, OneError> {
    for _ in 0..2 {
        let existing = t
            .provider
            .read_file(&t.token, &t.repo, path, &t.branch)
            .await?;
        let (mut node, prior) = match &existing {
            Some(file) => (
                Node::parse(&file.content)
                    .map_err(|e| OneError::invalid(format!("{path} in the registry {e}")))?,
                Some(file.sha.as_str()),
            ),
            None if scope == "registry" => (create.cloned().unwrap_or_else(Node::map), None),
            None => (
                create
                    .cloned()
                    .ok_or_else(|| OneError::not_found(format!("{path} does not exist")))?,
                None,
            ),
        };
        let before = existing.as_ref().map(|f| f.content.clone());
        ever_one_registry::merge(&mut node, changes);
        let text = node.to_yaml();
        if before.as_deref() == Some(text.as_str()) {
            return Ok(None);
        }
        let message = format!(
            "chore({scope}): {} {path}",
            if prior.is_some() { "update" } else { "add" }
        );
        match t
            .provider
            .write_file(&t.token, &t.repo, path, &text, &message, &t.branch, prior)
            .await
        {
            Ok(sha) => return Ok(Some(sha)),
            Err(OneError::Conflict(_)) => {}
            Err(other) => return Err(other),
        }
    }
    Err(OneError::Conflict(format!(
        "registry-conflict: {path} changed concurrently; nothing was overwritten — try again"
    )))
}

/// Removes one file (no-op when absent).
pub(crate) async fn remove_file(t: &Target, path: &str, why: &str) -> Result<(), OneError> {
    if let Some(file) = t
        .provider
        .read_file(&t.token, &t.repo, path, &t.branch)
        .await?
    {
        t.provider
            .delete_file(
                &t.token,
                &t.repo,
                path,
                &format!("chore(registry): remove {path} ({why})"),
                &t.branch,
                &file.sha,
            )
            .await?;
    }
    Ok(())
}

/// The project-entry patch for the facts the platform owns (name, pointer, render, deploy).
pub(crate) fn project_patch(p: &store::Project) -> Node {
    let mut repo = vec![
        ("host".to_owned(), Node::str(&p.provider)),
        ("owner".to_owned(), Node::str(&p.owner)),
        ("repo".to_owned(), Node::str(&p.repo)),
    ];
    // On the default branch the key goes (a null patch removes it), so a stale `ref` left by an
    // earlier branch never points the read-back somewhere else.
    repo.push((
        "ref".to_owned(),
        if p.branch == "main" {
            Node::Null
        } else {
            Node::str(&p.branch)
        },
    ));
    let mut entries = vec![
        ("name".to_owned(), Node::str(&p.name)),
        ("dataRepo".to_owned(), Node::Map(repo)),
    ];
    if let Some(r) = &p.renderer {
        entries.push((
            "render".to_owned(),
            Node::Map(vec![("renderer".to_owned(), Node::str(r))]),
        ));
    }
    if let Some(t) = &p.deploy_target {
        entries.push((
            "deploy".to_owned(),
            Node::Map(vec![("target".to_owned(), Node::str(t))]),
        ));
    }
    Node::Map(entries)
}

/// A brand-new entry (Zero's key order) for a project being registered.
pub(crate) fn new_entry(p: &store::Project, notes: Option<String>) -> Node {
    ever_one_registry::NewProject {
        name: p.name.clone(),
        host: p.provider.clone(),
        owner: p.owner.clone(),
        repo: p.repo.clone(),
        git_ref: (p.branch != "main").then(|| p.branch.clone()),
        // Zero knows three origins; a project mirrored from Git (`registry`) or adopted another
        // way writes none rather than one Zero would refuse.
        seeded_from: p
            .seeded_from
            .clone()
            .filter(|s| matches!(s.as_str(), "template" | "prompt" | "import")),
        notes,
        renderer: p.renderer.clone(),
        deploy_target: p.deploy_target.clone(),
    }
    .to_node()
}

/// Commits a project's entry (create or read-merge). Errors are returned for the caller to decide
/// whether they are fatal.
pub(crate) async fn commit_project(
    t: &Target,
    p: &store::Project,
    notes: Option<String>,
    replace: bool,
) -> Result<Option<String>, OneError> {
    let created = new_entry(p, notes);
    let issues = ever_one_registry::validate_project(&created);
    if !issues.is_empty() {
        return Err(OneError::invalid(format!(
            "the registry entry would not be valid: {}",
            issues
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("; ")
        )));
    }
    if replace {
        return replace_file(t, &p.registry_path, &created).await;
    }
    merge_file(t, &p.registry_path, &project_patch(p), Some(&created)).await
}

/// Writes `node` as the whole file (a deleted project's leftover entry is replaced, not merged
/// into). Returns the commit sha.
async fn replace_file(t: &Target, path: &str, node: &Node) -> Result<Option<String>, OneError> {
    let text = node.to_yaml();
    for _ in 0..2 {
        let existing = t
            .provider
            .read_file(&t.token, &t.repo, path, &t.branch)
            .await?;
        if existing.as_ref().is_some_and(|f| f.content == text) {
            return Ok(None);
        }
        let prior = existing.as_ref().map(|f| f.sha.as_str());
        let message = format!("chore(registry): replace {path}");
        match t
            .provider
            .write_file(&t.token, &t.repo, path, &text, &message, &t.branch, prior)
            .await
        {
            Ok(sha) => return Ok(Some(sha)),
            Err(OneError::Conflict(_)) => {}
            Err(other) => return Err(other),
        }
    }
    Err(OneError::conflict(format!(
        "{path} kept changing; try again"
    )))
}

/// Writes `ever.yml`, `team.yml` and every project entry from the platform's rows (read-merge:
/// keys the platform does not own are kept). Returns the last commit sha.
pub(crate) async fn sync(
    deps: &Deps,
    t: &Target,
    workspace: WorkspaceId,
    team_handle: &str,
    members: &[(String, String)],
) -> Result<Option<String>, OneError> {
    let mut last = None;
    let mut workspace_patch = ever_one_registry::new_workspace(team_handle);
    // The team's defaults go with it (R45); none set removes the block.
    let team_defaults = {
        let mut conn = deps.pool.acquire().await.map_err(store::pg)?;
        crate::defaults::get(&mut conn, workspace).await?
    };
    if let Node::Map(entries) = &mut workspace_patch {
        entries.push((
            "defaults".to_owned(),
            crate::defaults::patch(&team_defaults),
        ));
    }
    if let Some(sha) = merge_file(
        t,
        ever_one_registry::WORKSPACE_FILE,
        &workspace_patch,
        Some(&workspace_patch),
    )
    .await?
    {
        last = Some(sha);
    }
    if !members.is_empty() {
        // team.yml's member list is owned by the platform: replaced, not merged item by item.
        let team = ever_one_registry::team_file(members);
        if let Some(sha) = merge_file(t, ever_one_registry::TEAM_FILE, &team, Some(&team)).await? {
            last = Some(sha);
        }
    }
    let mut conn = deps.pool.acquire().await.map_err(store::pg)?;
    let projects = store::list(&mut conn, workspace).await?;
    let tombstoned = store::tombstones(&mut conn, workspace).await?;
    drop(conn);
    // Entries of deleted projects that could not be removed at the time go now (the read-back
    // only reads, with the installation's read-only token, so a sync is where this is retried).
    // A slug a live Zero project holds again is not removed: that project's entry replaces it
    // below. App projects (spec 022 decision 3) have no entry, so they neither hold a slug here
    // nor get one written.
    let held = |slug: &str| projects.iter().any(|p| p.slug == slug && p.kind == "zero");
    for slug in tombstoned.iter().filter(|s| !held(s)) {
        let path = format!("projects/{slug}.yml");
        match remove_file(t, &path, "project deleted").await {
            Ok(()) => {
                let mut conn = deps.pool.acquire().await.map_err(store::pg)?;
                store::forget_tombstone(&mut conn, workspace, slug).await?;
            }
            Err(error) => tracing::warn!(%slug, %error, "registry entry still not removed"),
        }
    }
    for p in projects
        .iter()
        .filter(|p| p.status != "archived" && p.kind == "zero")
    {
        let replace = tombstoned.contains(&p.slug);
        if let Some(sha) = commit_project(t, p, None, replace).await? {
            last = Some(sha);
        }
        let mut conn = deps.pool.acquire().await.map_err(store::pg)?;
        store::set_committed(&mut conn, &p.id, true).await?;
        if replace {
            store::forget_tombstone(&mut conn, workspace, &p.slug).await?;
        }
    }
    Ok(last)
}

/// Describes a registry for the API.
pub(crate) fn describe(r: &Registry) -> serde_json::Value {
    serde_json::json!({
        "provider": r.provider, "owner": r.owner, "repo": r.repo, "branch": r.branch,
        "last_synced_sha": r.last_synced_sha,
    })
}
