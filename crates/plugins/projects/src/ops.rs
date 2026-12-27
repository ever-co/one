//! Project operations — one implementation behind the HTTP routes and the actions (assistant,
//! `/v1/actions`, MCP, CLI). Every write: the row change, the audit entry and the live event in
//! one transaction; the Git write (as the person) around it.

use ever_one_core::{AccountId, OneError, PendingEvent, Principal, WorkspaceId};
use ever_one_db::{OutboxWriter, PgConnection};
use ever_one_vcs_api::{RepoRef, parse_repo_url, repo_slug};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::Deps;
use crate::registry_io::{self, Target};
use crate::request_keys::Claim;
use crate::store::{self, Project};

/// Who is acting, and where.
pub(crate) struct Actor {
    pub(crate) principal: Principal,
    pub(crate) account: AccountId,
    pub(crate) workspace: WorkspaceId,
}

pub(crate) async fn publish(
    tx: &mut PgConnection,
    workspace: WorkspaceId,
    kind: &str,
    data: Value,
) -> Result<(), OneError> {
    OutboxWriter::append(
        tx,
        &PendingEvent::new(format!("projects:{workspace}"), kind, data),
    )
    .await
    .map_err(OneError::from)?;
    Ok(())
}

pub(crate) async fn audit(
    tx: &mut PgConnection,
    actor: &Actor,
    action: &str,
    target: &str,
    data: Value,
) -> Result<(), OneError> {
    ever_one_audit::record(
        tx,
        &ever_one_audit::Entry::new(&actor.principal, action)
            .in_workspace(actor.workspace)
            .target(target.to_owned())
            .data(data),
    )
    .await
    .map_err(OneError::from)?;
    Ok(())
}

pub(crate) async fn get(
    deps: &Deps,
    workspace: WorkspaceId,
    slug: &str,
) -> Result<Project, OneError> {
    // R70: validate the slug before any query; outside the workspace is plain not-found.
    if slug.is_empty()
        || slug.len() > 120
        || !slug
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'.' || b == b'_')
    {
        return Err(OneError::not_found("project"));
    }
    let mut conn = deps.pool.acquire().await.map_err(store::pg)?;
    store::by_slug(&mut conn, workspace, slug)
        .await?
        .ok_or_else(|| OneError::not_found("project"))
}

/// Create a project: a new data repo under `owner` (default: the person's own account).
#[derive(Debug, Deserialize, Serialize)]
pub(crate) struct Create {
    pub(crate) name: String,
    pub(crate) owner: Option<String>,
    /// Left out: the team's default, else private (R45).
    #[serde(default)]
    pub(crate) visibility: Option<String>,
    pub(crate) provider: Option<String>,
    /// How the project is set up (R41): from a template, or from a prompt the person writes.
    /// Recorded in the registry entry (`setup.seededFrom`, `setup.notes`) for `0` to apply.
    #[serde(default)]
    pub(crate) seed: Option<Seed>,
    /// `zero` (the default: a new data repo) or `app` (no data repo, spec 022 / H01 decision 3).
    #[serde(default)]
    pub(crate) kind: Option<String>,
    /// Makes the call happen once (spec 083): the same key in the workspace answers the
    /// project it made, for 30 days.
    #[serde(default)]
    pub(crate) request_key: Option<String>,
}

/// The project a live request key of this caller made for this request (spec 083); a key
/// whose project is gone is refused rather than reused, and one the caller used for another
/// request is `request-key-mismatch`. Another caller's key of the same
/// name is theirs.
async fn keyed(deps: &Deps, actor: &Actor, claim: &Claim) -> Result<Option<Project>, OneError> {
    let mut conn = deps.pool.acquire().await.map_err(store::pg)?;
    let Some(id) = crate::request_keys::find(&mut conn, actor.workspace, claim).await? else {
        return Ok(None);
    };
    match store::by_id(&mut conn, &id).await? {
        Some(p) if p.workspace_id == actor.workspace.to_string() => Ok(Some(p)),
        _ => Err(OneError::Conflict(
            "request-key-used: the project this key made is gone; use another key".into(),
        )),
    }
}

/// A new project's seed (R41).
#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "lowercase", deny_unknown_fields)]
pub(crate) enum Seed {
    /// A named template (a token).
    Template { template: String },
    /// What the person wants, in their words.
    Prompt { prompt: String },
}

/// `(seeded_from, notes)` for the registry entry; the prompt is kept to 1,000 characters.
fn seed_of(seed: Option<&Seed>) -> Result<(&'static str, Option<String>), OneError> {
    match seed {
        None => Ok(("template", None)),
        Some(Seed::Template { template }) => {
            let t = template.trim();
            if t.is_empty()
                || t.len() > 64
                || !t.bytes().all(|b| {
                    b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'/' | b'@')
                })
            {
                return Err(OneError::invalid(
                    "a template is a short token (e.g. `blog`)",
                ));
            }
            Ok(("template", Some(format!("template: {t}"))))
        }
        Some(Seed::Prompt { prompt }) => {
            let p: String = prompt.trim().chars().take(1000).collect();
            if p.is_empty() {
                return Err(OneError::invalid("describe the project in a few words"));
            }
            Ok(("prompt", Some(p)))
        }
    }
}

pub(crate) fn private() -> String {
    "private".into()
}

fn check_visibility(v: &str) -> Result<(), OneError> {
    if v == "public" || v == "private" {
        Ok(())
    } else {
        Err(OneError::invalid("visibility is `public` or `private`"))
    }
}

/// The Git host of a new project when the person names none: GitHub when it is configured, else
/// the first configured host the person is connected to, else the first host (whose refusal then
/// says to connect it). Hosts register in plugin order, so without the connection check a host the
/// person never connected (Bitbucket Cloud sorts first) would be picked over the one they did.
async fn default_provider(
    deps: &Deps,
    wanted: Option<&str>,
    account: AccountId,
) -> Result<String, OneError> {
    if let Some(p) = wanted {
        return Ok(p.to_owned());
    }
    let ids: Vec<String> = deps.vcs.list().into_iter().map(|(id, _)| id).collect();
    if ids.iter().any(|id| id == "github") {
        return Ok("github".into());
    }
    for id in &ids {
        let Some(host) = deps.vcs.get(id) else {
            continue;
        };
        // A host whose token cannot be read is skipped here; naming it explicitly still reports why.
        if matches!(host.user_token(account).await, Ok(Some(_))) {
            return Ok(id.clone());
        }
    }
    ids.into_iter().next().ok_or_else(|| {
        OneError::invalid("host-unsupported: no Git host is configured on this installation")
    })
}

/// Registers the entry in the registry (when connected) and records whether it landed.
async fn register_entry(
    deps: &Deps,
    actor: &Actor,
    p: &Project,
    notes: Option<String>,
) -> Result<bool, OneError> {
    let Some(t) = registry_io::target(deps, actor.workspace, actor.account).await? else {
        return Ok(false);
    };
    // A deleted project's slug, taken again while its old entry is still in Git: the new entry
    // replaces the old one (never merges into it), and only then is the tombstone forgotten.
    let mut conn = deps.pool.acquire().await.map_err(store::pg)?;
    let tombstoned = store::tombstones(&mut conn, actor.workspace)
        .await?
        .contains(&p.slug);
    drop(conn);
    registry_io::commit_project(&t, p, notes, tombstoned).await?;
    let mut conn = deps.pool.acquire().await.map_err(store::pg)?;
    store::set_committed(&mut conn, &p.id, true).await?;
    if tombstoned {
        store::forget_tombstone(&mut conn, actor.workspace, &p.slug).await?;
    }
    Ok(true)
}

/// Asks the host to watch a newly connected repo (GitLab adds its push hook). A failure is
/// reported, never fatal: the reconciler still reads HEAD when it can (R54).
async fn watch(
    host: &dyn ever_one_vcs_api::VcsProvider,
    actor: &Actor,
    token: &str,
    repo: &RepoRef,
) {
    if let Err(e) = host
        .watch_repo(actor.workspace, actor.account, token, repo)
        .await
    {
        tracing::warn!(repo = %repo.full_name(), error = %e, "projects: the host could not watch the repo");
    }
}

/// Creating or importing a repository works through the person's own Git connection: never from
/// a team's single sign-on session, a key approved from one, or the assistant asked in one
/// (spec 011 T-b).
fn own_connection(actor: &Actor) -> Result<(), OneError> {
    if actor.principal.team_sso() {
        return Err(OneError::forbidden(
            "creating or importing a repository uses your own Git connection: do it from your \
             full sign-in, not your team's single sign-on",
        ));
    }
    Ok(())
}

pub(crate) async fn create(deps: &Deps, actor: &Actor, input: Create) -> Result<Project, OneError> {
    let claim = Claim::of(
        input.request_key.as_deref(),
        &actor.principal,
        "projects.create",
        &serde_json::to_value(&input).map_err(OneError::internal)?,
        &[],
    )?;
    if let Some(claim) = &claim
        && let Some(made) = keyed(deps, actor, claim).await?
    {
        return Ok(made);
    }
    match input.kind.as_deref() {
        None | Some("zero") => {}
        Some("app") => return create_app(deps, actor, input, claim.as_ref()).await,
        Some(other) => {
            return Err(OneError::invalid(format!(
                "invalid-input: a project's kind is `zero` or `app`, not `{other}`"
            )));
        }
    }
    own_connection(actor)?;
    let name = input.name.trim();
    let repo_name = repo_slug(name);
    if repo_name.is_empty() || !ever_one_registry::valid_project_name(&repo_name) {
        return Err(OneError::invalid(
            "invalid-input: a project name needs letters or digits",
        ));
    }
    // R45: the creator's choice, else the team's default, else private.
    let visibility = if let Some(v) = input.visibility.clone() {
        v
    } else {
        let mut conn = deps.pool.acquire().await.map_err(store::pg)?;
        crate::defaults::visibility(&crate::defaults::get(&mut conn, actor.workspace).await?)
    };
    check_visibility(&visibility)?;
    let (seeded_from, notes) = seed_of(input.seed.as_ref())?;
    let provider_id = default_provider(deps, input.provider.as_deref(), actor.account).await?;
    let (host, token) = registry_io::token_for(deps, &provider_id, actor.account).await?;
    let owner = match input.owner.filter(|o| !o.trim().is_empty()) {
        Some(o) => o,
        None => host.whoami(&token).await?.login,
    };
    let wanted = RepoRef {
        host: provider_id.clone(),
        owner: owner.clone(),
        repo: repo_name.clone(),
    };
    if let Some(existing) = host.repo(&token, &wanted).await? {
        return Err(OneError::Conflict(format!(
            "name-collision: {}/{} already exists — pick another name or import it",
            existing.owner, existing.name
        )));
    }
    let created = host
        .create_repo(&token, &owner, &repo_name, visibility == "private")
        .await?;
    watch(
        &*host,
        actor,
        &token,
        &RepoRef {
            host: provider_id.clone(),
            owner: created.owner.clone(),
            repo: created.name.clone(),
        },
    )
    .await;
    insert_project(
        deps,
        actor,
        &created.owner,
        &created.name,
        &created.default_branch,
        &provider_id,
        &visibility,
        seeded_from,
        &repo_name,
        notes,
        claim.as_ref(),
    )
    .await
}

/// An app project (spec 022 / H01 decision 3): no data repo, no registry entry, no watch. Its
/// resources name their own sources; the platform's rows are its record (Q-H01-1).
async fn create_app(
    deps: &Deps,
    actor: &Actor,
    input: Create,
    claim: Option<&Claim>,
) -> Result<Project, OneError> {
    let name = input.name.trim();
    let base = repo_slug(name);
    if base.is_empty() || !ever_one_registry::valid_project_name(&base) {
        return Err(OneError::invalid(
            "invalid-input: a project name needs letters or digits",
        ));
    }
    if ever_one_project_registry_api::zone_clash(&base) {
        return Err(OneError::invalid(format!(
            "invalid-input: `{base}` would take a host of One's dev or stage on the sites zone: \
             a project name may not be `www`, `dev` or `stage`, or start with `dev-` or `stage-`"
        )));
    }
    if input.owner.is_some() || input.provider.is_some() || input.seed.is_some() {
        return Err(OneError::invalid(
            "invalid-input: an app project has no repository (owner, provider and seed are for Zero projects)",
        ));
    }
    let visibility = if let Some(v) = input.visibility.clone() {
        v
    } else {
        let mut conn = deps.pool.acquire().await.map_err(store::pg)?;
        crate::defaults::visibility(&crate::defaults::get(&mut conn, actor.workspace).await?)
    };
    check_visibility(&visibility)?;
    let mut tx = deps.pool.begin().await.map_err(store::pg)?;
    // The key before the row: a concurrent call with the same key waits
    // here, then answers this project.
    if let Some(claim) = claim
        && !crate::request_keys::claim(&mut tx, actor.workspace, claim).await?
    {
        drop(tx);
        return keyed(deps, actor, claim)
            .await?
            .ok_or_else(|| OneError::internal("a request key vanished"));
    }
    let slug = store::unique_slug(&mut tx, actor.workspace, &base).await?;
    let project = insert_app(&mut tx, actor, &slug, &visibility).await?;
    // The key gets its project in the transaction that makes it.
    if let Some(claim) = claim {
        crate::request_keys::fill(&mut tx, actor.workspace, claim, &project.id).await?;
    }
    tx.commit().await.map_err(store::pg)?;
    Ok(project)
}

/// Inserts an app project called `slug`, with its audit entry and `project.created`, in the
/// caller's transaction.
async fn insert_app(
    tx: &mut PgConnection,
    actor: &Actor,
    slug: &str,
    visibility: &str,
) -> Result<Project, OneError> {
    let id = ulid::Ulid::new().to_string();
    store::insert(
        tx,
        &store::NewRow {
            id: &id,
            workspace: actor.workspace,
            slug,
            name: slug,
            provider: "",
            owner: "",
            repo: "",
            branch: "",
            visibility,
            seeded_from: "app",
            deploy_target: None,
            renderer: None,
            created_by: Some(actor.account.to_string()),
            kind: "app",
        },
    )
    .await?;
    audit(
        tx,
        actor,
        "project.created",
        &format!("project:{id}"),
        json!({ "slug": slug, "kind": "app" }),
    )
    .await?;
    publish(
        tx,
        actor.workspace,
        "project.created",
        json!({ "id": id, "slug": slug }),
    )
    .await?;
    store::by_id(tx, &id)
        .await?
        .ok_or_else(|| OneError::internal("the project vanished"))
}

/// The app project `name` makes in the actor's workspace, created when there is none (spec 080
/// / H59: the "Imported" project adopted things go to). The slug is locked for the
/// transaction, so two callers at once get one project, never `imported` and `imported-2`.
pub(crate) async fn ensure_app(
    deps: &Deps,
    actor: &Actor,
    name: &str,
) -> Result<Project, OneError> {
    let slug = repo_slug(name.trim());
    if slug.is_empty() || !ever_one_registry::valid_project_name(&slug) {
        return Err(OneError::invalid(
            "invalid-input: a project name needs letters or digits",
        ));
    }
    let mut tx = deps.pool.begin().await.map_err(store::pg)?;
    sqlx::query("SELECT pg_advisory_xact_lock(hashtext($1))")
        .bind(format!("p_projects.ensure:{}:{slug}", actor.workspace))
        .execute(&mut *tx)
        .await
        .map_err(store::pg)?;
    if let Some(found) = store::by_slug(&mut tx, actor.workspace, &slug).await? {
        tx.commit().await.map_err(store::pg)?;
        return Ok(found);
    }
    let visibility =
        crate::defaults::visibility(&crate::defaults::get(&mut tx, actor.workspace).await?);
    let project = insert_app(&mut tx, actor, &slug, &visibility).await?;
    tx.commit().await.map_err(store::pg)?;
    Ok(project)
}

/// Import an existing repo (R41: `setup.notes` is a short README summary, never the README).
#[derive(Debug, Deserialize)]
pub(crate) struct Import {
    pub(crate) repo_url: String,
    pub(crate) name: Option<String>,
    pub(crate) branch: Option<String>,
    #[serde(default = "private")]
    pub(crate) visibility: String,
}

/// A repository URL: a configured host's own parser first (a self-managed instance has its own
/// address), then the built-in one.
fn parse_any(deps: &Deps, url: &str) -> Option<(String, String, String)> {
    deps.vcs
        .list()
        .iter()
        .filter_map(|(id, _)| deps.vcs.get(id))
        .find_map(|h| h.parse_url(url))
        .map(|r| (r.host, r.owner, r.repo))
        .or_else(|| parse_repo_url(url))
}

pub(crate) async fn import(deps: &Deps, actor: &Actor, input: Import) -> Result<Project, OneError> {
    own_connection(actor)?;
    check_visibility(&input.visibility)?;
    let (provider_id, owner, repo) = match parse_any(deps, &input.repo_url) {
        Some(parsed) => parsed,
        None if deps.vcs.get("fake").is_some() => {
            // The fake host accepts bare `owner/repo` under its own id.
            let (o, r) = input.repo_url.trim().split_once('/').ok_or_else(|| {
                OneError::invalid("host-unsupported: that is not a repository URL")
            })?;
            ("fake".to_owned(), o.to_owned(), r.to_owned())
        }
        None => {
            return Err(OneError::invalid(
                "host-unsupported: that Git host is not connected on this installation",
            ));
        }
    };
    let provider_id = if deps.vcs.get(&provider_id).is_none() && deps.vcs.get("fake").is_some() {
        "fake".to_owned()
    } else {
        provider_id
    };
    let (host, token) = registry_io::token_for(deps, &provider_id, actor.account).await?;
    let repo_ref = RepoRef {
        host: provider_id.clone(),
        owner,
        repo,
    };
    let summary = host.repo(&token, &repo_ref).await?.ok_or_else(|| {
        OneError::not_found("repo-not-found: that repository does not exist or you cannot see it")
    })?;
    // The host's own spelling of the repo, not what was typed (case, `.git`, a moved path).
    let repo_ref = RepoRef {
        host: provider_id.clone(),
        owner: summary.owner.clone(),
        repo: summary.name.clone(),
    };
    watch(&*host, actor, &token, &repo_ref).await;
    let branch = match input.branch.filter(|b| !b.trim().is_empty()) {
        Some(b) => {
            if !host.branches(&token, &repo_ref).await?.contains(&b) {
                return Err(OneError::invalid(format!(
                    "branch-not-found: `{b}` does not exist"
                )));
            }
            b
        }
        None => summary.default_branch.clone(),
    };
    let notes = host
        .readme(&token, &repo_ref)
        .await
        .ok()
        .flatten()
        .map(|r| ever_one_registry::summarize_readme(&r))
        .filter(|s| !s.is_empty());
    let name = input
        .name
        .as_deref()
        .map(repo_slug)
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| repo_slug(&summary.name));
    insert_project(
        deps,
        actor,
        &summary.owner,
        &summary.name,
        &branch,
        &provider_id,
        &input.visibility,
        "import",
        &name,
        notes,
        None,
    )
    .await
}

#[allow(clippy::too_many_arguments, reason = "every field of a new project")]
async fn insert_project(
    deps: &Deps,
    actor: &Actor,
    owner: &str,
    repo: &str,
    branch: &str,
    provider: &str,
    visibility: &str,
    seeded_from: &str,
    name: &str,
    notes: Option<String>,
    claim: Option<&Claim>,
) -> Result<Project, OneError> {
    if ever_one_project_registry_api::zone_clash(name) {
        return Err(OneError::invalid(format!(
            "invalid-input: `{name}` would take a host of One's dev or stage on the sites zone: \
             a project name may not be `www`, `dev` or `stage`, or start with `dev-` or `stage-`"
        )));
    }
    let id = ulid::Ulid::new().to_string();
    let mut tx = deps.pool.begin().await.map_err(store::pg)?;
    // The key before the row: a concurrent call with the same key waits
    // here, then answers this project.
    if let Some(claim) = claim
        && !crate::request_keys::claim(&mut tx, actor.workspace, claim).await?
    {
        drop(tx);
        return keyed(deps, actor, claim)
            .await?
            .ok_or_else(|| OneError::internal("a request key vanished"));
    }
    let slug = store::unique_slug(&mut tx, actor.workspace, name).await?;
    // The registry file is named after the slug, so two projects never share an entry.
    store::insert(
        &mut tx,
        &store::NewRow {
            id: &id,
            workspace: actor.workspace,
            slug: &slug,
            name: &slug,
            provider,
            owner,
            repo,
            branch,
            visibility,
            seeded_from,
            deploy_target: None,
            renderer: None,
            created_by: Some(actor.account.to_string()),
            kind: "zero",
        },
    )
    .await?;
    if let Some(claim) = claim {
        crate::request_keys::fill(&mut tx, actor.workspace, claim, &id).await?;
    }
    let project = store::by_id(&mut tx, &id)
        .await?
        .ok_or_else(|| OneError::internal("the project vanished"))?;
    store::upsert_watch(&mut tx, &project).await?;
    audit(
        &mut tx,
        actor,
        if seeded_from == "import" {
            "project.imported"
        } else {
            "project.created"
        },
        &format!("project:{id}"),
        json!({ "slug": slug, "repo": format!("{owner}/{repo}"), "provider": provider }),
    )
    .await?;
    publish(
        &mut tx,
        actor.workspace,
        "project.created",
        json!({ "id": id, "slug": slug }),
    )
    .await?;
    tx.commit().await.map_err(store::pg)?;

    // Git last: the row exists either way; a failed registry write is honest (registry_committed).
    if let Err(error) = register_entry(deps, actor, &project, notes).await {
        tracing::warn!(project = %id, %error, "registry entry not committed");
    }
    let mut conn = deps.pool.acquire().await.map_err(store::pg)?;
    store::by_id(&mut conn, &id)
        .await?
        .ok_or_else(|| OneError::internal("the project vanished"))
}

/// Update the facts the platform owns (read-merge into the entry, R8).
#[derive(Debug, Default, Deserialize)]
pub(crate) struct Update {
    pub(crate) visibility: Option<String>,
    #[serde(default, deserialize_with = "some")]
    #[allow(clippy::option_option, reason = "absent vs null in a JSON merge patch")]
    pub(crate) deploy_target: Option<Option<String>>,
    #[serde(default, deserialize_with = "some")]
    #[allow(clippy::option_option, reason = "absent vs null in a JSON merge patch")]
    pub(crate) renderer: Option<Option<String>>,
}

#[allow(clippy::option_option, reason = "absent vs null in a JSON merge patch")]
fn some<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<Option<String>>, D::Error> {
    Option::<String>::deserialize(d).map(Some)
}

fn token_ok(t: &str) -> bool {
    !t.is_empty()
        && t.len() <= 64
        && t.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'@' | b'/'))
}

/// Replaces a project's labels with `labels` (spec 044 / H23 decision 7): the platform's `ever.*`
/// keys stay as they are and cannot be set by a person. Labels are part of the envelope: no
/// registry entry or release changes.
///
/// # Errors
/// Not found; a label set the rules refuse.
pub(crate) async fn set_labels(
    deps: &Deps,
    actor: &Actor,
    slug: &str,
    labels: &Value,
) -> Result<Project, OneError> {
    use ever_one_resources_api::labels;
    let project = get(deps, actor.workspace, slug).await?;
    let wanted = labels::from_json(labels).map_err(OneError::invalid)?;
    let current = labels::from_json(&project.labels).unwrap_or_default();
    let next = labels::apply_user_write(&current, &wanted).map_err(OneError::invalid)?;
    let value = labels::to_json(&next);
    let mut tx = deps.pool.begin().await.map_err(store::pg)?;
    store::set_labels(&mut tx, &project.id, &value).await?;
    audit(
        &mut tx,
        actor,
        "project.labels_set",
        &format!("project:{}", project.id),
        json!({ "labels": value }),
    )
    .await?;
    publish(
        &mut tx,
        actor.workspace,
        "project.updated",
        json!({ "id": project.id, "slug": project.slug, "change": "labels" }),
    )
    .await?;
    let updated = store::by_id(&mut tx, &project.id)
        .await?
        .ok_or_else(|| OneError::not_found("project"))?;
    tx.commit().await.map_err(store::pg)?;
    Ok(updated)
}

pub(crate) async fn update(
    deps: &Deps,
    actor: &Actor,
    slug: &str,
    input: Update,
) -> Result<Project, OneError> {
    let project = get(deps, actor.workspace, slug).await?;
    if let Some(v) = &input.visibility {
        check_visibility(v)?;
    }
    for t in [&input.deploy_target, &input.renderer]
        .into_iter()
        .flatten()
        .flatten()
    {
        if !token_ok(t) {
            return Err(OneError::invalid(
                "targets and renderers are short tokens (e.g. `ever`, `solid`)",
            ));
        }
    }
    let mut tx = deps.pool.begin().await.map_err(store::pg)?;
    store::update_fields(
        &mut tx,
        &project.id,
        input.visibility.as_deref(),
        input.deploy_target.as_ref().map(Option::as_deref),
        input.renderer.as_ref().map(Option::as_deref),
    )
    .await?;
    audit(&mut tx, actor, "project.updated", &format!("project:{}", project.id), json!({
        "visibility": input.visibility, "deploy_target": input.deploy_target, "renderer": input.renderer,
    }))
    .await?;
    publish(
        &mut tx,
        actor.workspace,
        "project.updated",
        json!({ "id": project.id, "slug": project.slug }),
    )
    .await?;
    let updated = store::by_id(&mut tx, &project.id)
        .await?
        .ok_or_else(|| OneError::not_found("project"))?;
    tx.commit().await.map_err(store::pg)?;

    // An app project has no registry entry (spec 022 / H01 decision 3).
    if updated.kind != "zero" {
        return Ok(updated);
    }
    if let Some(t) = registry_io::target(deps, actor.workspace, actor.account).await? {
        let mut patch = registry_io::project_patch(&updated);
        // A cleared token removes the key from the entry (and nothing else).
        if matches!(input.deploy_target, Some(None)) {
            patch.set(
                "deploy",
                ever_one_registry::Node::Map(vec![(
                    "target".into(),
                    ever_one_registry::Node::Null,
                )]),
            );
        }
        if matches!(input.renderer, Some(None)) {
            patch.set(
                "render",
                ever_one_registry::Node::Map(vec![(
                    "renderer".into(),
                    ever_one_registry::Node::Null,
                )]),
            );
        }
        registry_io::merge_file(&t, &updated.registry_path, &patch, None).await?;
    }
    Ok(updated)
}

/// Refuses a project that still holds live things (spec 022 / H01, Q-H01-9), as an environment
/// that holds resources is refused: 409 `not-empty`, with counts by kind and never a name.
fn refuse_if_held(
    project: &Project,
    held: &[ever_one_project_registry_api::Holding],
    note: &str,
) -> Result<(), OneError> {
    if held.is_empty() {
        return Ok(());
    }
    let what: Vec<String> = held
        .iter()
        .map(ever_one_project_registry_api::Holding::phrase)
        .collect();
    Err(OneError::Conflict(format!(
        "not-empty: `{}` still holds {}; delete them first{note}",
        project.slug,
        what.join(" and ")
    )))
}

/// R44: delete removes platform rows only — never the data repo — and needs the slug typed. A
/// project that still holds live resources is refused (spec 022 / H01, Q-H01-9): asked once
/// before the registry entry is touched, and again while every holder holds the project against
/// new things, until the row's removal has committed.
pub(crate) async fn delete(
    deps: &Deps,
    actor: &Actor,
    slug: &str,
    confirm: &str,
) -> Result<(), OneError> {
    let project = get(deps, actor.workspace, slug).await?;
    if confirm != project.slug {
        return Err(OneError::invalid(
            "type the project's slug to confirm deleting it",
        ));
    }
    // Answered before the registry entry is touched, so a refusal leaves it as it was.
    refuse_if_held(
        &project,
        &deps.holders.of(actor.workspace, &project.id).await?,
        "",
    )?;
    // The registry entry goes first (before the transaction: it is a host call), since a row
    // deleted while its entry stays would be read back. When the entry cannot be removed now, a
    // tombstone keeps the read-back from re-creating it until the entry is gone from Git; the next
    // registry sync tries the removal again.
    let mut entry_removed = !project.registry_committed;
    if !entry_removed
        && let Ok(Some(t)) = registry_io::target(deps, actor.workspace, actor.account).await
    {
        match registry_io::remove_file(&t, &project.registry_path, "project deleted").await {
            Ok(()) => entry_removed = true,
            Err(error) => {
                tracing::warn!(project = %project.id, %error, "registry entry not removed");
            }
        }
    }
    // Asked again with the project held: a resource being made now is counted, and one asked for
    // after the row's removal commits finds the project gone. Held in the holders' own
    // transactions, taken before this plugin's connection (as a resource's creation does).
    let holds = deps.holders.hold(actor.workspace, &project.id).await?;
    // Made in the moment between the two answers: the entry may already be gone from Git (the
    // read-back then shows the project as dangling, R42, until it is deleted again).
    let note = if project.registry_committed && entry_removed {
        " (its registry entry is already removed; delete the project again once it is empty)"
    } else {
        ""
    };
    let removed = match refuse_if_held(&project, holds.held(), note) {
        Ok(()) => remove_row(deps, actor, &project, entry_removed).await,
        Err(refused) => Err(refused),
    };
    holds.release().await;
    removed
}

/// The project's rows, in one transaction: a tombstone when its registry entry is still in Git,
/// the row, its audit entry and `project.deleted`.
async fn remove_row(
    deps: &Deps,
    actor: &Actor,
    project: &Project,
    entry_removed: bool,
) -> Result<(), OneError> {
    let mut tx = deps.pool.begin().await.map_err(store::pg)?;
    if !entry_removed {
        store::tombstone(&mut tx, actor.workspace, &project.slug).await?;
    }
    store::delete(&mut tx, &project.id).await?;
    audit(
        &mut tx,
        actor,
        "project.deleted",
        &format!("project:{}", project.id),
        json!({
            "slug": project.slug, "repo": format!("{}/{}", project.owner, project.repo),
        }),
    )
    .await?;
    publish(
        &mut tx,
        actor.workspace,
        "project.deleted",
        json!({ "id": project.id, "slug": project.slug }),
    )
    .await?;
    tx.commit().await.map_err(store::pg)?;
    Ok(())
}

/// Soft archive (R44): the watch stops, Git is untouched.
pub(crate) async fn set_archived(
    deps: &Deps,
    actor: &Actor,
    slug: &str,
    archived: bool,
) -> Result<Project, OneError> {
    let project = get(deps, actor.workspace, slug).await?;
    let mut tx = deps.pool.begin().await.map_err(store::pg)?;
    store::set_status(
        &mut tx,
        &project.id,
        if archived { "archived" } else { "active" },
    )
    .await?;
    store::set_watches_status(
        &mut tx,
        &project.id,
        if archived { "uninstalled" } else { "active" },
    )
    .await?;
    ever_one_audit::record(
        &mut tx,
        &ever_one_audit::Entry::new(
            &actor.principal,
            if archived {
                "project.disconnected"
            } else {
                "project.reconnected"
            },
        )
        .in_workspace(actor.workspace)
        .target(format!("project:{}", project.id))
        .data(json!({}))
        // R133: the request that reverses it.
        .undo(json!({
            "method": "POST",
            "path": format!(
                "/v1/projects/{}/{}",
                project.slug,
                if archived { "reconnect" } else { "disconnect" }
            ),
        })),
    )
    .await
    .map_err(OneError::from)?;
    publish(
        &mut tx,
        actor.workspace,
        "project.updated",
        json!({ "id": project.id, "slug": project.slug }),
    )
    .await?;
    let updated = store::by_id(&mut tx, &project.id)
        .await?
        .ok_or_else(|| OneError::not_found("project"))?;
    tx.commit().await.map_err(store::pg)?;
    Ok(updated)
}

/// Re-point a project at another repo / branch (re-wires the watch, re-commits the entry).
#[derive(Debug, Deserialize)]
pub(crate) struct Repoint {
    pub(crate) repo_url: String,
    pub(crate) branch: Option<String>,
}

pub(crate) async fn repoint(
    deps: &Deps,
    actor: &Actor,
    slug: &str,
    input: Repoint,
) -> Result<Project, OneError> {
    let project = get(deps, actor.workspace, slug).await?;
    if project.kind != "zero" {
        return Err(OneError::invalid(
            "invalid-input: an app project has no repository to re-point (its resources name \
             their own sources)",
        ));
    }
    let (provider_id, owner, repo) = parse_any(deps, &input.repo_url)
        .or_else(|| {
            let (o, r) = input.repo_url.trim().split_once('/')?;
            Some((project.provider.clone(), o.to_owned(), r.to_owned()))
        })
        .ok_or_else(|| OneError::invalid("host-unsupported: that is not a repository URL"))?;
    let provider_id = if deps.vcs.get(&provider_id).is_some() {
        provider_id
    } else {
        project.provider.clone()
    };
    let (host, token) = registry_io::token_for(deps, &provider_id, actor.account).await?;
    let repo_ref = RepoRef {
        host: provider_id.clone(),
        owner,
        repo,
    };
    let summary = host.repo(&token, &repo_ref).await?.ok_or_else(|| {
        OneError::not_found("repo-not-found: that repository does not exist or you cannot see it")
    })?;
    let branch = input
        .branch
        .filter(|b| !b.trim().is_empty())
        .unwrap_or_else(|| summary.default_branch.clone());
    if summary.owner.eq_ignore_ascii_case(&project.owner)
        && summary.name.eq_ignore_ascii_case(&project.repo)
        && branch == project.branch
    {
        return Err(OneError::invalid(
            "repo-unchanged: the project already points there",
        ));
    }
    let repo_ref = RepoRef {
        host: provider_id.clone(),
        owner: summary.owner.clone(),
        repo: summary.name.clone(),
    };
    if !host.branches(&token, &repo_ref).await?.contains(&branch) {
        return Err(OneError::invalid(format!(
            "branch-not-found: `{branch}` does not exist"
        )));
    }
    watch(&*host, actor, &token, &repo_ref).await;
    let mut tx = deps.pool.begin().await.map_err(store::pg)?;
    store::repoint(
        &mut tx,
        &project.id,
        &provider_id,
        &summary.owner,
        &summary.name,
        &branch,
    )
    .await?;
    let updated = store::by_id(&mut tx, &project.id)
        .await?
        .ok_or_else(|| OneError::not_found("project"))?;
    store::upsert_watch(&mut tx, &updated).await?;
    audit(
        &mut tx,
        actor,
        "project.repointed",
        &format!("project:{}", project.id),
        json!({
            "from": format!("{}/{}@{}", project.owner, project.repo, project.branch),
            "to": format!("{}/{}@{}", updated.owner, updated.repo, updated.branch),
        }),
    )
    .await?;
    publish(
        &mut tx,
        actor.workspace,
        "project.updated",
        json!({ "id": project.id, "slug": project.slug }),
    )
    .await?;
    tx.commit().await.map_err(store::pg)?;
    if let Some(t) = registry_io::target(deps, actor.workspace, actor.account).await? {
        registry_io::merge_file(
            &t,
            &updated.registry_path,
            &registry_io::project_patch(&updated),
            None,
        )
        .await?;
    }
    Ok(updated)
}

/// R42: a pointer whose repo is gone is marked `dangling` (and back to `active` when it returns).
pub(crate) async fn check_pointer(
    deps: &Deps,
    actor: &Actor,
    project: Project,
) -> Result<Project, OneError> {
    if !matches!(project.status.as_str(), "active" | "dangling") {
        return Ok(project);
    }
    let Some(host) = deps.vcs.get(&project.provider) else {
        return Ok(project);
    };
    let Ok(Some(token)) = host.user_token(actor.account).await else {
        return Ok(project);
    };
    let repo = RepoRef {
        host: project.provider.clone(),
        owner: project.owner.clone(),
        repo: project.repo.clone(),
    };
    let reachable = match host.repo(&token, &repo).await {
        Ok(found) => found.is_some(),
        Err(_) => return Ok(project),
    };
    set_pointer(deps, actor.workspace, project, reachable).await
}

/// Marks an active project `dangling` when its repository cannot be found, or brings back one
/// that this marked dangling when it can again (R42). Watches follow, and the change is audited.
pub(crate) async fn set_pointer(
    deps: &Deps,
    workspace: WorkspaceId,
    project: Project,
    reachable: bool,
) -> Result<Project, OneError> {
    // A project dangling for another reason (its registry entry gone) is not this check's to
    // bring back; one that is archived or provisioning is left alone.
    let lost = match (project.status.as_str(), reachable) {
        ("active", false) => true,
        ("dangling", true) if project.pointer_lost => false,
        _ => return Ok(project),
    };
    let mut tx = deps.pool.begin().await.map_err(store::pg)?;
    // Compare-and-set on the status and the address that were checked: a disconnect or a
    // repoint meanwhile wins.
    let changed = if lost {
        store::pointer_lost(&mut tx, &project).await?
    } else {
        store::pointer_found(&mut tx, &project).await?
    };
    if !changed {
        tx.rollback().await.map_err(store::pg)?;
        return Ok(project);
    }
    store::set_watches_status(
        &mut tx,
        &project.id,
        if lost { "suspended" } else { "active" },
    )
    .await?;
    ever_one_audit::record(
        &mut tx,
        &ever_one_audit::Entry::new(
            &Principal::System,
            if lost {
                "project.dangling"
            } else {
                "project.restored"
            },
        )
        .in_workspace(workspace)
        .target(format!("project:{}", project.id))
        .data(json!({
            "slug": project.slug,
            "reason": if lost { "its repository cannot be found" } else { "its repository is back" },
        })),
    )
    .await
    .map_err(OneError::from)?;
    publish(
        &mut tx,
        workspace,
        "project.updated",
        json!({ "id": project.id, "slug": project.slug }),
    )
    .await?;
    let updated = store::by_id(&mut tx, &project.id)
        .await?
        .ok_or_else(|| OneError::not_found("project"))?;
    tx.commit().await.map_err(store::pg)?;
    Ok(updated)
}

/// Connect (or create) the workspace's `ever-workspace` registry repo, then sync it.
#[derive(Debug, Deserialize)]
pub(crate) struct ConnectRegistry {
    pub(crate) owner: Option<String>,
    pub(crate) repo: Option<String>,
    #[serde(default)]
    pub(crate) create: bool,
    pub(crate) provider: Option<String>,
}

pub(crate) async fn connect_registry(
    deps: &Deps,
    actor: &Actor,
    input: ConnectRegistry,
) -> Result<Value, OneError> {
    let provider_id = default_provider(deps, input.provider.as_deref(), actor.account).await?;
    let (host, token) = registry_io::token_for(deps, &provider_id, actor.account).await?;
    let owner = match input.owner.filter(|o| !o.trim().is_empty()) {
        Some(o) => o,
        None => host.whoami(&token).await?.login,
    };
    let name = input
        .repo
        .map(|r| repo_slug(&r))
        .filter(|r| !r.is_empty())
        .unwrap_or_else(|| ever_one_registry::REGISTRY_REPO.to_owned());
    let repo_ref = RepoRef {
        host: provider_id.clone(),
        owner: owner.clone(),
        repo: name.clone(),
    };
    let summary = match host.repo(&token, &repo_ref).await? {
        Some(existing) => existing,
        None if input.create => host.create_repo(&token, &owner, &name, true).await?,
        None => {
            return Err(OneError::not_found(
                "repo-not-found: create it, or pick an existing registry repo",
            ));
        }
    };
    // The registry is watched like a data repo, so entries written in Git are read back (R9).
    watch(
        &*host,
        actor,
        &token,
        &RepoRef {
            host: provider_id.clone(),
            owner: summary.owner.clone(),
            repo: summary.name.clone(),
        },
    )
    .await;
    let registry = store::Registry {
        provider: provider_id,
        owner: summary.owner,
        repo: summary.name,
        branch: summary.default_branch,
        last_synced_sha: None,
    };
    let mut tx = deps.pool.begin().await.map_err(store::pg)?;
    store::set_registry(&mut tx, actor.workspace, &registry).await?;
    audit(
        &mut tx,
        actor,
        "registry.connected",
        &format!("registry:{}/{}", registry.owner, registry.repo),
        json!({}),
    )
    .await?;
    publish(&mut tx, actor.workspace, "registry.updated", json!({})).await?;
    tx.commit().await.map_err(store::pg)?;
    sync_registry(deps, actor).await?;
    Ok(registry_io::describe(&registry))
}

pub(crate) async fn sync_registry(deps: &Deps, actor: &Actor) -> Result<Option<String>, OneError> {
    let Some(t): Option<Target> = registry_io::target(deps, actor.workspace, actor.account).await?
    else {
        return Err(OneError::invalid(
            "registry-not-connected: connect a ever-workspace repo first",
        ));
    };
    let mut conn = deps.pool.acquire().await.map_err(store::pg)?;
    let ws = ever_one_tenancy::workspaces::get_for(&mut conn, actor.workspace, actor.account)
        .await
        .map_err(OneError::from)?
        .ok_or_else(|| OneError::not_found("workspace"))?;
    let members: Vec<(String, String)> =
        ever_one_tenancy::workspaces::members(&mut conn, actor.workspace)
            .await
            .map_err(OneError::from)?
            .into_iter()
            .map(|m| (m.email, m.role))
            .collect();
    drop(conn);
    // Git first (R9): entries written elsewhere are read back before the platform writes, so a
    // sync never overwrites a change it has not seen. The platform's own commit is not recorded as
    // read: the next read-back confirms it (and finds nothing to change).
    if let Err(e) = crate::registry_pull::pull(deps, actor.workspace).await {
        tracing::warn!(error = %e, "projects: read-back before sync failed");
    }
    let sha = registry_io::sync(deps, &t, actor.workspace, &ws.slug, &members).await?;
    let mut tx = deps.pool.begin().await.map_err(store::pg)?;
    audit(
        &mut tx,
        actor,
        "registry.synced",
        "registry",
        json!({ "commit": sha }),
    )
    .await?;
    publish(&mut tx, actor.workspace, "registry.updated", json!({})).await?;
    tx.commit().await.map_err(store::pg)?;
    Ok(sha)
}

pub(crate) async fn disconnect_registry(deps: &Deps, actor: &Actor) -> Result<(), OneError> {
    let mut tx = deps.pool.begin().await.map_err(store::pg)?;
    store::clear_registry(&mut tx, actor.workspace).await?;
    audit(
        &mut tx,
        actor,
        "registry.disconnected",
        "registry",
        json!({}),
    )
    .await?;
    publish(&mut tx, actor.workspace, "registry.updated", json!({})).await?;
    tx.commit().await.map_err(store::pg)?;
    Ok(())
}
