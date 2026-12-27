//! The registry read-back (rules R1, R9; spec 007 decision 6): Git is canonical, Postgres
//! mirrors addresses.
//!
//! A team's `ever-workspace` repo is watched like a data repo. When its HEAD moves past
//! `last_synced_sha` (a push, or the 15-minute reconciler), every `projects/<name>.yml` is read
//! with the watch credential and applied:
//! - a new entry becomes a project (`seeded_from = registry`) with its own watch;
//! - a changed `dataRepo` re-points the project (Git wins);
//! - a committed project whose entry is gone becomes `dangling` (R42): its watch stops, its repo
//!   is untouched, and it comes back when the entry does;
//! - an entry Zero's strict reader refuses is skipped and audited, never half-applied;
//! - a new or re-pointed address is mirrored only when a member of the team can see that repo
//!   with their own connected account. The watch credential (a GitHub App installation) can read
//!   repos the team cannot, so a registry entry must never be a way to reach them.
//!
//! The platform's own writes are read-merge (R8) and record `last_synced_sha`, so reading them back
//! changes nothing.

use ever_one_core::{OneError, Principal, WorkspaceId};
use ever_one_registry::Node;
use ever_one_vcs_api::RepoRef;
use serde_json::json;
use sqlx::PgConnection;

use crate::Deps;
use crate::ops::publish;
use crate::store::{self, Project};

/// One parsed `projects/<slug>.yml`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Entry {
    pub(crate) slug: String,
    pub(crate) name: String,
    pub(crate) host: String,
    pub(crate) owner: String,
    pub(crate) repo: String,
    pub(crate) branch: Option<String>,
}

/// An entry from its file, `Err` with Zero's reasons when the strict reader would refuse it.
pub(crate) fn entry(file: &str, text: &str) -> Result<Entry, String> {
    let slug = file
        .strip_suffix(".yml")
        .ok_or_else(|| "not a .yml file".to_owned())?;
    if !ever_one_registry::valid_project_name(slug) {
        return Err(format!("`{slug}` is not a valid project name"));
    }
    let node = Node::parse(text).map_err(|e| format!("the file {e}"))?;
    let issues = ever_one_registry::validate_project(&node);
    if !issues.is_empty() {
        return Err(issues
            .iter()
            .map(|i| format!("{i:?}"))
            .collect::<Vec<_>>()
            .join("; "));
    }
    let data = node
        .get("dataRepo")
        .ok_or_else(|| "no dataRepo".to_owned())?;
    let field = |k: &str| {
        data.get_str(k)
            .map(str::to_owned)
            .filter(|v| !v.is_empty())
            .ok_or_else(|| format!("dataRepo.{k} is missing"))
    };
    Ok(Entry {
        slug: slug.to_owned(),
        name: node.get_str("name").unwrap_or(slug).to_owned(),
        host: field("host")?,
        owner: field("owner")?,
        repo: field("repo")?,
        branch: data.get_str("ref").map(str::to_owned),
    })
}

/// What a read-back did.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Pulled {
    pub(crate) created: usize,
    pub(crate) repointed: usize,
    pub(crate) dangling: usize,
    pub(crate) restored: usize,
    pub(crate) invalid: usize,
}

async fn record(
    conn: &mut PgConnection,
    action: &str,
    target: String,
    data: serde_json::Value,
) -> Result<(), OneError> {
    ever_one_audit::record(
        conn,
        &ever_one_audit::Entry::new(&Principal::System, action)
            .target(target)
            .data(data),
    )
    .await
    .map(|_| ())
    .map_err(OneError::from)
}

/// Reads the team's registry back when its HEAD moved; `Ok(None)` when there is nothing to read
/// (no registry, no watch credential, or nothing new).
///
/// # Errors
/// Storage and host failures (the caller skips one team's failure).
pub(crate) async fn pull(deps: &Deps, workspace: WorkspaceId) -> Result<Option<Pulled>, OneError> {
    let mut conn = deps.pool.acquire().await.map_err(store::pg)?;
    let Some(reg) = store::registry(&mut conn, workspace).await? else {
        return Ok(None);
    };
    drop(conn);
    let Some(host) = deps.vcs.get(&reg.provider) else {
        return Ok(None);
    };
    let repo = RepoRef {
        host: reg.provider.clone(),
        owner: reg.owner.clone(),
        repo: reg.repo.clone(),
    };
    // Tombstones newer than this read are not judged by it: a project deleted while this pass
    // was reading Git keeps its tombstone even though the listing below may predate its entry.
    let read_at: time::OffsetDateTime = {
        let mut conn = deps.pool.acquire().await.map_err(store::pg)?;
        sqlx::query_scalar("SELECT now()")
            .fetch_one(&mut *conn)
            .await
            .map_err(store::pg)?
    };
    let Some(head) = host.watch_head(workspace, &repo, &reg.branch).await? else {
        return Ok(None);
    };
    if reg.last_synced_sha.as_deref() == Some(head.as_str()) {
        return Ok(None);
    }
    let Some(files) = host.watch_list(workspace, &repo, "projects", &head).await? else {
        return Ok(None);
    };
    let mut entries = Vec::new();
    let mut invalid: Vec<(String, String)> = Vec::new();
    #[allow(
        clippy::case_sensitive_file_extension_comparisons,
        reason = "Zero reads `projects/*.yml` exactly; `.YML` is not an entry"
    )]
    let yml = |f: &&String| f.ends_with(".yml");
    for file in files.iter().filter(yml) {
        let Some(text) = host
            .watch_file(workspace, &repo, &format!("projects/{file}"), &head)
            .await?
        else {
            continue;
        };
        match entry(file, &text) {
            Ok(e) => entries.push(e),
            Err(why) => invalid.push((file.clone(), why)),
        }
    }
    // Every listed entry counts as present, readable or not: one Zero refuses is left as it is,
    // never taken for a removal.
    let present: Vec<String> = files
        .iter()
        .filter_map(|f| f.strip_suffix(".yml").map(str::to_owned))
        .collect();
    // New and re-pointed addresses must be visible to the team itself (checked before the
    // transaction: these are host calls).
    let existing = {
        let mut conn = deps.pool.acquire().await.map_err(store::pg)?;
        store::list(&mut conn, workspace).await?
    };
    let tombstoned = {
        let mut conn = deps.pool.acquire().await.map_err(store::pg)?;
        store::clear_tombstones(&mut conn, workspace, &present, read_at).await?;
        store::tombstones(&mut conn, workspace).await?
    };
    let mut accepted = Vec::new();
    for e in entries {
        if tombstoned.contains(&e.slug) {
            continue;
        }
        let branch = e.branch.clone().unwrap_or_else(|| "main".to_owned());
        let known = existing
            .iter()
            .find(|p| p.slug == e.slug)
            .is_some_and(|p| same_address(p, &e, &branch));
        if known || team_can_see(deps, workspace, &e).await? {
            accepted.push(e);
        } else {
            invalid.push((
                format!("{}.yml", e.slug),
                "no member of this team can see that repository".to_owned(),
            ));
        }
    }
    let pulled = apply(deps, workspace, &accepted, &invalid, &present).await?;
    // The team's defaults, as Git says (R45, R9: Git wins). An invalid `ever.yml` changes nothing.
    if let Some(text) = host
        .watch_file(workspace, &repo, ever_one_registry::WORKSPACE_FILE, &head)
        .await?
        && let Ok(file) = ever_one_registry::Node::parse(&text)
        && let Some(from_git) = crate::defaults::from_workspace_file(&file)
    {
        let mut conn = deps.pool.acquire().await.map_err(store::pg)?;
        crate::defaults::mirror(
            &mut conn,
            workspace,
            &from_git,
            read_at,
            reg.last_synced_sha.is_none(),
        )
        .await?;
    }
    let mut conn = deps.pool.acquire().await.map_err(store::pg)?;
    store::synced(&mut conn, workspace, &head).await?;
    Ok(Some(pulled))
}

/// Whether a member of the team who may create projects (`projects:create`) can see the entry's
/// repo with their own connected account (the first twenty such members are asked). A viewer, or
/// someone outside the team who can push to the registry, cannot bring a repo in this way.
async fn team_can_see(deps: &Deps, workspace: WorkspaceId, e: &Entry) -> Result<bool, OneError> {
    let repo = RepoRef {
        host: e.host.clone(),
        owner: e.owner.clone(),
        repo: e.repo.clone(),
    };
    member_can_see(deps, workspace, &repo, "projects:create").await
}

/// Whether a member of the team holding `permission` can see `repo` with their own connected
/// account (the first twenty such members are asked).
pub(crate) async fn member_can_see(
    deps: &Deps,
    workspace: WorkspaceId,
    repo: &RepoRef,
    permission: &str,
) -> Result<bool, OneError> {
    match member_access(deps, workspace, repo, permission).await {
        Access::Seen => Ok(true),
        Access::NotSeen => Ok(false),
        // No conclusion: the read-back fails and retries rather than recording the entry as
        // invalid at this HEAD.
        Access::Unknown => Err(OneError::internal(
            "could not check whether a member can see the repository",
        )),
    }
}

/// A host's answer that a member cannot see the repo (or has no working token for it): a
/// conclusion, unlike an outage.
fn cannot_see(e: &OneError) -> bool {
    matches!(e, OneError::Forbidden(_) | OneError::NotFound(_))
}

/// What asking the team's members about a repo found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Access {
    /// A member can see it.
    Seen,
    /// Every member asked answered, and none can.
    NotSeen,
    /// No member could see it, but some answer failed (the host or the database was down): no
    /// conclusion, so nothing changes.
    Unknown,
}

/// Asks the team's members holding `permission` whether they can see `repo` with their own
/// connected account (the first twenty such members are asked).
pub(crate) async fn member_access(
    deps: &Deps,
    workspace: WorkspaceId,
    repo: &RepoRef,
    permission: &str,
) -> Access {
    ask_members(deps, workspace, repo, permission, false)
        .await
        .0
}

/// [`member_access`], with how many members answered: `NotSeen` with nobody asked (no member has
/// a connected account) says nothing about the repository itself.
///
/// `strict` is for deciding that a repository is *gone* (R42): only "not found" counts as an
/// answer. A refused token (revoked, SAML, an app taken away) says something about the token,
/// not the repository, so it concludes nothing; and stopping at the member cap without anyone
/// seeing it concludes nothing either.
pub(crate) async fn ask_members(
    deps: &Deps,
    workspace: WorkspaceId,
    repo: &RepoRef,
    permission: &str,
    strict: bool,
) -> (Access, usize) {
    let Some(host) = deps.vcs.get(&repo.host) else {
        return (Access::NotSeen, 0);
    };
    let members = {
        let Ok(mut conn) = deps.pool.acquire().await else {
            return (Access::Unknown, 0);
        };
        let Ok(members) = ever_one_tenancy::workspaces::members(&mut conn, workspace).await else {
            return (Access::Unknown, 0);
        };
        members
    };
    let mut asked = 0;
    let mut unsure = false;
    for m in members {
        let Ok(granted) = deps.tenancy.permissions_of(workspace, m.account_id).await else {
            unsure = true;
            continue;
        };
        if !granted.is_some_and(|p| p.contains(permission)) {
            continue;
        }
        let token = match host.user_token(m.account_id).await {
            Ok(Some(token)) => token,
            Ok(None) => continue,
            Err(e) if cannot_see(&e) => continue,
            Err(_) => {
                unsure = true;
                continue;
            }
        };
        match host.repo(&token, repo).await {
            Ok(Some(_)) => return (Access::Seen, asked + 1),
            Ok(None) => {}
            Err(OneError::NotFound(_)) if strict => {}
            Err(_) if strict => unsure = true,
            // A revoked app, a failed token refresh, SAML not authorised: this member cannot.
            Err(e) if cannot_see(&e) => {}
            Err(_) => unsure = true,
        }
        asked += 1;
        if asked >= 20 {
            unsure |= strict;
            break;
        }
    }
    if unsure {
        (Access::Unknown, asked)
    } else {
        (Access::NotSeen, asked)
    }
}

fn same_address(p: &Project, e: &Entry, branch: &str) -> bool {
    p.provider == e.host
        && p.owner.eq_ignore_ascii_case(&e.owner)
        && p.repo.eq_ignore_ascii_case(&e.repo)
        && p.branch == branch
}

async fn apply(
    deps: &Deps,
    workspace: WorkspaceId,
    entries: &[Entry],
    invalid: &[(String, String)],
    present: &[String],
) -> Result<Pulled, OneError> {
    let mut pulled = Pulled {
        invalid: invalid.len(),
        ..Pulled::default()
    };
    let mut tx = deps.pool.begin().await.map_err(store::pg)?;
    for (file, why) in invalid {
        record(
            &mut tx,
            "registry.entry_invalid",
            format!("registry:projects/{file}"),
            json!({ "workspace": workspace.to_string(), "reason": why }),
        )
        .await?;
    }
    let existing = store::list(&mut tx, workspace).await?;
    for e in entries {
        // A host this installation does not have is listed but not mirrored.
        if deps.vcs.get(&e.host).is_none() {
            continue;
        }
        let branch = e.branch.clone().unwrap_or_else(|| "main".to_owned());
        if let Some(p) = existing.iter().find(|p| p.slug == e.slug) {
            // An app project (spec 022) has no registry entry: an entry that happens to share
            // its slug is not its address, and never turns it into a Zero project.
            if p.kind != "zero" {
                continue;
            }
            follow(&mut tx, workspace, p, e, &branch, &mut pulled).await?;
        } else if mirror(&mut tx, workspace, e, &branch).await? {
            pulled.created += 1;
        }
    }
    // Committed projects whose entry is gone from Git: dangling, never deleted (R42, R44).
    for p in existing.iter().filter(|p| {
        p.kind == "zero"
            && p.registry_committed
            && p.status == "active"
            && !present.contains(&p.slug)
    }) {
        store::set_status(&mut tx, &p.id, "dangling").await?;
        store::set_watches_status(&mut tx, &p.id, "suspended").await?;
        record(
            &mut tx,
            "project.dangling",
            format!("project:{}", p.id),
            json!({ "slug": p.slug, "reason": "its registry entry is gone" }),
        )
        .await?;
        publish(
            &mut tx,
            workspace,
            "project.updated",
            json!({ "id": p.id, "slug": p.slug }),
        )
        .await?;
        pulled.dangling += 1;
    }
    tx.commit().await.map_err(store::pg)?;
    Ok(pulled)
}

/// Brings an existing project in line with its entry: its address (Git wins), back from
/// dangling, committed.
async fn follow(
    tx: &mut PgConnection,
    workspace: WorkspaceId,
    p: &Project,
    e: &Entry,
    branch: &str,
    pulled: &mut Pulled,
) -> Result<(), OneError> {
    let mut changed = false;
    if !same_address(p, e, branch) {
        // In a savepoint: a repo that already backs another project of the team (two entries
        // swapping repos) is skipped and audited, never a failure that stalls the read-back.
        let mut sp = sqlx::Connection::begin(&mut *tx).await.map_err(store::pg)?;
        match store::repoint(&mut sp, &p.id, &e.host, &e.owner, &e.repo, branch).await {
            Ok(()) => {
                sp.commit().await.map_err(store::pg)?;
                pulled.repointed += 1;
                changed = true;
            }
            Err(OneError::Conflict(why)) => {
                sp.rollback().await.map_err(store::pg)?;
                record(
                    tx,
                    "registry.entry_skipped",
                    format!("registry:projects/{}.yml", e.slug),
                    json!({ "workspace": workspace.to_string(), "reason": why }),
                )
                .await?;
            }
            Err(other) => return Err(other),
        }
    }
    // A project the pointer check found gone (R42) comes back only when its entry now points
    // somewhere else; one dangling because its entry was missing comes back with the entry.
    if p.status == "dangling" && (!p.pointer_lost || changed) {
        store::set_status(tx, &p.id, "active").await?;
        store::set_watches_status(tx, &p.id, "active").await?;
        store::clear_pointer_lost(tx, &p.id).await?;
        pulled.restored += 1;
        changed = true;
    }
    if !p.registry_committed {
        store::set_committed(tx, &p.id, true).await?;
    }
    if changed {
        if let Some(updated) = store::by_id(tx, &p.id).await? {
            store::upsert_watch(tx, &updated).await?;
        }
        publish(
            tx,
            workspace,
            "project.updated",
            json!({ "id": p.id, "slug": p.slug }),
        )
        .await?;
    }
    Ok(())
}

/// A new entry becomes a watched project; `false` when its repo already backs another project of
/// the team (skipped and audited, never mirrored twice).
async fn mirror(
    tx: &mut PgConnection,
    workspace: WorkspaceId,
    e: &Entry,
    branch: &str,
) -> Result<bool, OneError> {
    let id = ulid::Ulid::new().to_string();
    let mut sp = sqlx::Connection::begin(&mut *tx).await.map_err(store::pg)?;
    let inserted = store::insert(
        &mut sp,
        &store::NewRow {
            id: &id,
            workspace,
            slug: &e.slug,
            name: &e.slug,
            provider: &e.host,
            owner: &e.owner,
            repo: &e.repo,
            branch,
            visibility: "private",
            seeded_from: "registry",
            deploy_target: None,
            renderer: None,
            created_by: None,
            kind: "zero",
        },
    )
    .await;
    match inserted {
        Ok(()) => sp.commit().await.map_err(store::pg)?,
        Err(OneError::Conflict(why)) => {
            sp.rollback().await.map_err(store::pg)?;
            record(
                tx,
                "registry.entry_skipped",
                format!("registry:projects/{}.yml", e.slug),
                json!({ "workspace": workspace.to_string(), "reason": why }),
            )
            .await?;
            return Ok(false);
        }
        Err(other) => return Err(other),
    }
    store::set_committed(tx, &id, true).await?;
    let Some(project) = store::by_id(tx, &id).await? else {
        return Ok(false);
    };
    store::upsert_watch(tx, &project).await?;
    record(
        tx,
        "project.mirrored",
        format!("project:{id}"),
        json!({ "slug": e.slug, "repo": format!("{}/{}", e.owner, e.repo) }),
    )
    .await?;
    publish(
        tx,
        workspace,
        "project.created",
        json!({ "id": id, "slug": e.slug }),
    )
    .await?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::entry;

    #[test]
    fn entries_read_as_zero_writes_them() {
        let text = "name: blog\ndataRepo:\n  host: github\n  owner: acme\n  repo: blog-data\n  ref: live\nsetup:\n  seededFrom: import\n";
        let e = entry("blog.yml", text).unwrap();
        assert_eq!(e.slug, "blog");
        assert_eq!(
            (e.host.as_str(), e.owner.as_str(), e.repo.as_str()),
            ("github", "acme", "blog-data")
        );
        assert_eq!(e.branch.as_deref(), Some("live"));
        assert!(entry("blog.yaml", text).is_err(), "only .yml");
        assert!(entry("-bad.yml", text).is_err(), "Zero's name rule");
        assert!(entry("blog.yml", "name: blog\n").is_err(), "no dataRepo");
    }
}
