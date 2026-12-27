//! Environment and resource operations — one implementation behind the actions (assistant,
//! `/v1/actions`, MCP, the CLI) and the routes under `/v1/resources`. Every write: the row
//! change, the outbox event and the audit entry in one transaction; a Zero project's Git write
//! (as the person, read-merge) before it (constitution III).

use ever_one_core::{AccountId, Authorizer as _, OneError, PendingEvent, Principal, WorkspaceId};
use ever_one_db::{OutboxWriter, PgConnection};
use ever_one_project_registry_api::{ConfigFile, ConfigWrite, ProjectRef};
use ever_one_resources_api::deploy::EnvironmentDeploy;
use ever_one_resources_api::kinds::{NoReferences, Resolver};
use ever_one_resources_api::labels::{self, Labels, Selector};
use ever_one_resources_api::model::{
    EnvironmentKind, PlacementSpec, valid_custom_environment, valid_resource_name,
};
use ever_one_resources_api::schema::Problem;
use ever_one_resources_api::slots::PlacementRequest;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use time::OffsetDateTime;

use crate::Deps;
use crate::request_keys::Claim;
use crate::store::{self, Environment, NewEnvironment, NewResource, Resource, ResourceFilter};

/// Days a deleted resource can be restored (Q-H01-5: as projects).
pub(crate) const GRACE_DAYS: i32 = 7;
/// Days a purged definition stays in the archive (Q-H01-8).
pub(crate) const ARCHIVE_DAYS: i32 = 90;
/// The most rows one list returns.
pub(crate) const LIST_LIMIT: i64 = 500;

/// Who is acting, and where.
#[derive(Debug, Clone)]
pub(crate) struct Actor {
    pub(crate) principal: Principal,
    pub(crate) account: Option<AccountId>,
    pub(crate) workspace: WorkspaceId,
}

impl Actor {
    fn account(&self) -> Result<AccountId, OneError> {
        self.account
            .ok_or_else(|| OneError::forbidden("sign in required"))
    }
}

/// The topic every change of a workspace's environments and resources is published on.
pub(crate) fn topic(workspace: WorkspaceId) -> String {
    format!("resources:{workspace}")
}

pub(crate) async fn publish(
    tx: &mut PgConnection,
    workspace: WorkspaceId,
    kind: &str,
    data: Value,
) -> Result<(), OneError> {
    OutboxWriter::append(tx, &PendingEvent::new(topic(workspace), kind, data))
        .await
        .map_err(OneError::from)?;
    Ok(())
}

pub(crate) async fn audit(
    tx: &mut PgConnection,
    principal: &Principal,
    workspace: WorkspaceId,
    action: &str,
    target: &str,
    data: Value,
) -> Result<(), OneError> {
    ever_one_audit::record(
        tx,
        &ever_one_audit::Entry::new(principal, action)
            .in_workspace(workspace)
            .target(target.to_owned())
            .data(data),
    )
    .await
    .map_err(OneError::from)?;
    Ok(())
}

fn rfc3339(at: OffsetDateTime) -> String {
    at.format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_default()
}

/// The allow-listed facts of a resource event (decision 22).
pub(crate) fn resource_event(r: &Resource) -> Value {
    let mut event = json!({
        "id": r.id,
        "project_id": r.project_id,
        "environment_id": r.environment_id,
        "kind": r.kind,
        "name": r.name,
        "phase": r.status.get("phase").cloned().unwrap_or(Value::Null),
        "generation": r.generation,
        "observed_generation": r.observed_generation,
        "updated_at": rfc3339(r.updated_at),
    });
    // A per-ref instance (spec 033 / H12) says which ref and template it is.
    if r.is_instance() {
        event["ref_key"] = Value::from(r.ref_key.clone());
        event["preview_of"] = r.preview_of.clone().map_or(Value::Null, Value::from);
    }
    event
}

pub(crate) fn environment_event(e: &Environment) -> Value {
    json!({
        "id": e.id,
        "project_id": e.project_id,
        "environment_id": e.id,
        "kind": e.kind,
        "name": e.name,
        "updated_at": rfc3339(e.updated_at),
    })
}

fn problems_text(problems: &[Problem]) -> String {
    problems
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("; ")
}

/// Resolves a project of the actor's workspace (404 outside it) and makes sure it has its
/// built-in environments.
pub(crate) async fn project(
    deps: &Deps,
    workspace: WorkspaceId,
    slug: &str,
) -> Result<ProjectRef, OneError> {
    let project = deps.projects.resolve(workspace, slug).await?;
    let mut conn = deps.pool.acquire().await.map_err(store::pg)?;
    store::ensure_builtins(&mut conn, std::slice::from_ref(&project)).await?;
    Ok(project)
}

/// The custom environments a Zero project's `ever.yml` names (`environments:` keys that are not
/// built-ins), or `None` when there is no file to read (no token, no repository, no `ever.yml`).
async fn ever_yml_environments(
    deps: &Deps,
    project: &ProjectRef,
    as_account: AccountId,
) -> Option<Vec<String>> {
    let config = match deps
        .projects
        .read_config(
            project.workspace,
            Some(project),
            ConfigFile::ProjectConfig,
            as_account,
        )
        .await
    {
        // No file (or no repository any more) says nothing about the environments: only a
        // `ever.yml` that was read can remove a mirrored one.
        Ok(Some(config)) => config,
        Ok(None) => return None,
        Err(e) => {
            tracing::debug!(project = %project.id, error = %e, "resources: ever.yml not read");
            return None;
        }
    };
    Some(
        config
            .get("environments")
            .and_then(Value::as_object)
            .map(|envs| {
                envs.keys()
                    .filter(|name| valid_custom_environment(name))
                    .cloned()
                    .collect()
            })
            .unwrap_or_default(),
    )
}

/// Brings a Zero project's mirrored custom environments in line with its `ever.yml` (decision
/// 5: Git is canonical, the rows mirror it). A file that cannot be read changes nothing; a
/// mirrored environment that still holds resources is kept.
pub(crate) async fn sync_mirror(
    deps: &Deps,
    project: &ProjectRef,
    as_account: AccountId,
) -> Result<(), OneError> {
    if !project.is_zero() {
        return Ok(());
    }
    let Some(names) = ever_yml_environments(deps, project, as_account).await else {
        return Ok(());
    };
    let workspace = project.workspace;
    let mut tx = deps.pool.begin().await.map_err(store::pg)?;
    let live = store::environments(&mut tx, workspace, &project.id).await?;
    for name in &names {
        if live.iter().any(|e| &e.name == name) {
            continue;
        }
        let row = store::insert_environment(
            &mut tx,
            &NewEnvironment {
                project,
                name,
                protected: false,
                default_placement: None,
                labels: &Labels::new(),
                source: "ever.yml",
                created_by: None,
            },
        )
        .await?;
        if let Some(env) = row {
            publish(
                &mut tx,
                workspace,
                "environment.created",
                environment_event(&env),
            )
            .await?;
        }
    }
    for gone in live
        .iter()
        .filter(|e| e.source == "ever.yml" && !names.contains(&e.name))
    {
        // Under the row's lock, as a deletion by hand (spec 022 / H01, Q-H01-9).
        if !store::lock_environment(&mut tx, &gone.id).await?
            || store::resources_in(&mut tx, &gone.id).await? > 0
        {
            continue;
        }
        store::delete_environment(&mut tx, &gone.id).await?;
        publish(
            &mut tx,
            workspace,
            "environment.deleted",
            environment_event(gone),
        )
        .await?;
    }
    tx.commit().await.map_err(store::pg)
}

/// A Zero project's `ever.yml` write: committed (or already saying so), or refused. A write the
/// host defers (no Git connection now) is a refusal too: the row would otherwise exist without
/// its Git record and vanish at the next mirror refresh.
fn git_first(write: ConfigWrite) -> Result<ConfigWrite, OneError> {
    match write {
        ConfigWrite::Deferred { reason } => Err(OneError::Conflict(format!(
            "git-deferred: ever.yml could not be written now ({reason}); connect Git and try again"
        ))),
        done => Ok(done),
    }
}

// ── environments ────────────────────────────────────────────────────────────

pub(crate) async fn list_environments(
    deps: &Deps,
    actor: &Actor,
    slug: &str,
) -> Result<Vec<Environment>, OneError> {
    let project = project(deps, actor.workspace, slug).await?;
    if let Some(account) = actor.account {
        sync_mirror(deps, &project, account).await?;
    }
    let mut conn = deps.pool.acquire().await.map_err(store::pg)?;
    store::environments(&mut conn, actor.workspace, &project.id).await
}

async fn environment(
    deps: &Deps,
    workspace: WorkspaceId,
    id: &str,
) -> Result<Environment, OneError> {
    if !ever_one_resources_api::ids::is_id(id, ever_one_resources_api::ids::ENVIRONMENT) {
        return Err(OneError::not_found("environment"));
    }
    let mut conn = deps.pool.acquire().await.map_err(store::pg)?;
    store::environment_by_id(&mut conn, workspace, id)
        .await?
        .ok_or_else(|| OneError::not_found("environment"))
}

pub(crate) async fn get_environment(
    deps: &Deps,
    actor: &Actor,
    id: &str,
) -> Result<Environment, OneError> {
    environment(deps, actor.workspace, id).await
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CreateEnvironment {
    /// Makes the call happen once (spec 083): the same key in the workspace answers the
    /// environment it made, for 30 days.
    #[serde(default)]
    pub(crate) request_key: Option<String>,
    pub(crate) project: String,
    pub(crate) name: String,
    #[serde(default)]
    pub(crate) protected: Option<bool>,
    #[serde(default)]
    pub(crate) default_placement: Option<Value>,
    #[serde(default)]
    pub(crate) labels: Option<Labels>,
}

/// Checks an environment's default placement: its shape, and with the `Placement` slot that the
/// workspace may use the target (no resource yet, so no workload to hold against it).
async fn default_placement_of(
    deps: &Deps,
    actor: &Actor,
    environment: &str,
    value: Option<&Value>,
) -> Result<Option<Value>, OneError> {
    let Some(value) = value.filter(|v| !v.is_null()) else {
        return Ok(None);
    };
    let parsed = PlacementSpec::parse(value).map_err(OneError::invalid)?;
    let problems = deps
        .placement
        .validate(PlacementRequest {
            workspace: actor.workspace,
            principal: &actor.principal,
            kind: "",
            environment,
            placement: &parsed,
            workload: None,
            placed: false,
        })
        .await?;
    if !problems.is_empty() {
        return Err(OneError::invalid(format!(
            "invalid-placement: {}",
            problems_text(&problems)
        )));
    }
    serde_json::to_value(parsed)
        .map(Some)
        .map_err(OneError::internal)
}

/// Refuses a custom environment name that is taken in the project or that the rules refuse.
///
/// # Errors
/// [`OneError::Conflict`] `name-taken`; [`OneError::Invalid`] for a name the rules refuse.
async fn free_environment_name(
    deps: &Deps,
    workspace: WorkspaceId,
    project: &str,
    name: &str,
) -> Result<(), OneError> {
    let mut conn = deps.pool.acquire().await.map_err(store::pg)?;
    if store::environment_by_name(&mut conn, workspace, project, name)
        .await?
        .is_some()
    {
        return Err(OneError::Conflict(format!(
            "name-taken: the project already has an environment `{name}`"
        )));
    }
    if !valid_custom_environment(name) {
        return Err(OneError::invalid(
            "invalid-input: a custom environment name matches [a-z][a-z0-9-]{0,30} and is not \
             production, preview, development or branches",
        ));
    }
    Ok(())
}

/// Creates a custom environment (decision 4). On a Zero project `ever.yml` is written first, as
/// the person (read-merge, an attributed commit): a failing write leaves no row (A-H01-3).
pub(crate) async fn create_environment(
    deps: &Deps,
    actor: &Actor,
    input: CreateEnvironment,
) -> Result<(Environment, Option<ConfigWrite>), OneError> {
    let account = actor.account()?;
    let claim = Claim::of(
        input.request_key.as_deref(),
        &actor.principal,
        "resources.environments.create",
        &serde_json::to_value(&input).map_err(OneError::internal)?,
        &[],
    )?;
    if let Some(claim) = &claim
        && let Some(made) = keyed_environment(deps, actor, claim).await?
    {
        return Ok((made, None));
    }
    let name = input.name.trim();
    let project = project(deps, actor.workspace, &input.project).await?;
    sync_mirror(deps, &project, account).await?;
    // The name is checked before the key's transaction (which comes after a Zero project's
    // `ever.yml` commit, so it never spans it). A call with the same key that committed after
    // this one's key lookup is what took the name: its environment is the answer, never
    // `name-taken`. One still running when the name is checked
    // is met at the claim below, which waits for it.
    if let Err(taken) = free_environment_name(deps, actor.workspace, &project.id, name).await {
        if let Some(claim) = &claim
            && matches!(&taken, OneError::Conflict(why) if why.starts_with("name-taken"))
            && let Some(made) = keyed_environment(deps, actor, claim).await?
        {
            return Ok((made, None));
        }
        return Err(taken);
    }
    let labels = labels::apply_user_write(&Labels::new(), &input.labels.unwrap_or_default())
        .map_err(OneError::invalid)?;
    let placement =
        default_placement_of(deps, actor, name, input.default_placement.as_ref()).await?;
    let git = if project.is_zero() {
        let patch = json!({ "environments": { name: {} } });
        Some(git_first(
            deps.projects
                .patch_config(
                    actor.workspace,
                    Some(&project),
                    ConfigFile::ProjectConfig,
                    account,
                    &patch,
                )
                .await?,
        )?)
    } else {
        None
    };
    let mut tx = deps.pool.begin().await.map_err(store::pg)?;
    // The key before the row: a concurrent call with the same key waits
    // here, then answers this environment.
    if let Some(claim) = &claim
        && !crate::request_keys::claim(&mut tx, actor.workspace, claim).await?
    {
        drop(tx);
        let made = keyed_environment(deps, actor, claim)
            .await?
            .ok_or_else(|| OneError::internal("a request key vanished"))?;
        return Ok((made, None));
    }
    let env = store::insert_environment(
        &mut tx,
        &NewEnvironment {
            project: &project,
            name,
            protected: input.protected.unwrap_or(false),
            default_placement: placement.as_ref(),
            labels: &labels,
            source: if project.is_zero() {
                "ever.yml"
            } else {
                "platform"
            },
            created_by: Some(account.to_string()),
        },
    )
    .await?
    .ok_or_else(|| {
        OneError::Conflict(format!(
            "name-taken: the project already has an environment `{name}`"
        ))
    })?;
    if let Some(claim) = &claim {
        crate::request_keys::fill(&mut tx, actor.workspace, claim, &env.id).await?;
    }
    publish(
        &mut tx,
        actor.workspace,
        "environment.created",
        environment_event(&env),
    )
    .await?;
    audit(
        &mut tx,
        &actor.principal,
        actor.workspace,
        "environment.created",
        &env.id,
        json!({ "project": project.slug, "name": env.name, "git": git }),
    )
    .await?;
    tx.commit().await.map_err(store::pg)?;
    Ok((env, git))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct UpdateEnvironment {
    pub(crate) environment: String,
    #[serde(default)]
    pub(crate) protected: Option<bool>,
    /// `null` clears it.
    #[allow(clippy::option_option, reason = "absent (keep) is not null (clear)")]
    #[serde(default, deserialize_with = "some")]
    pub(crate) default_placement: Option<Option<Value>>,
    #[serde(default)]
    pub(crate) labels: Option<Labels>,
    /// The deploy settings, replaced whole (spec 031 decisions 9–11).
    #[serde(default)]
    pub(crate) deploy: Option<EnvironmentDeploy>,
}

/// Lets a field tell "absent" (`None`) from "null" (`Some(None)`).
#[allow(clippy::option_option, reason = "absent (keep) is not null (clear)")]
fn some<'de, D, T>(d: D) -> Result<Option<Option<T>>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(d).map(Some)
}

pub(crate) async fn update_environment(
    deps: &Deps,
    actor: &Actor,
    input: UpdateEnvironment,
) -> Result<Environment, OneError> {
    let current = environment(deps, actor.workspace, &input.environment).await?;
    let current_labels = labels::from_json(&current.labels).unwrap_or_default();
    let labels = match &input.labels {
        Some(wanted) => {
            labels::apply_user_write(&current_labels, wanted).map_err(OneError::invalid)?
        }
        None => current_labels,
    };
    let placement = match &input.default_placement {
        Some(value) => default_placement_of(deps, actor, &current.name, value.as_ref()).await?,
        None => current.default_placement.clone(),
    };
    let protected = input.protected.unwrap_or(current.protected);
    let mut settings = current.settings.clone();
    if let Some(deploy) = &input.deploy {
        deploy.check().map_err(OneError::invalid)?;
        if !settings.is_object() {
            settings = json!({});
        }
        settings[EnvironmentDeploy::KEY] =
            serde_json::to_value(deploy).map_err(|e| OneError::internal(e.to_string()))?;
    }
    let mut tx = deps.pool.begin().await.map_err(store::pg)?;
    let env = store::update_environment(
        &mut tx,
        &current.id,
        protected,
        placement.as_ref(),
        &labels,
        &settings,
    )
    .await?;
    publish(
        &mut tx,
        actor.workspace,
        "environment.updated",
        environment_event(&env),
    )
    .await?;
    audit(
        &mut tx,
        &actor.principal,
        actor.workspace,
        "environment.updated",
        &env.id,
        json!({ "protected": env.protected, "default_placement": env.default_placement,
                "labels": env.labels, "was_protected": current.protected,
                "deploy": env.settings.get(EnvironmentDeploy::KEY),
                "deploy_was": current.settings.get(EnvironmentDeploy::KEY) }),
    )
    .await?;
    tx.commit().await.map_err(store::pg)?;
    Ok(env)
}

/// Deletes a custom environment that holds no resources. The built-ins cannot be deleted. On a
/// Zero project the `ever.yml` entry is removed first (read-merge: `null` removes the key).
pub(crate) async fn delete_environment(
    deps: &Deps,
    actor: &Actor,
    id: &str,
) -> Result<(Environment, Option<ConfigWrite>), OneError> {
    let account = actor.account()?;
    let env = environment(deps, actor.workspace, id).await?;
    if EnvironmentKind::parse(&env.kind) != Some(EnvironmentKind::Custom) {
        return Err(OneError::Conflict(format!(
            "built-in: `{}` is a built-in environment and cannot be deleted",
            env.name
        )));
    }
    {
        let mut conn = deps.pool.acquire().await.map_err(store::pg)?;
        let held = store::resources_in(&mut conn, &env.id).await?;
        if held > 0 {
            return Err(OneError::Conflict(format!(
                "not-empty: `{}` still holds {held} resource(s); delete them first",
                env.name
            )));
        }
    }
    approved(
        deps,
        actor,
        &env.id,
        format!("environment:{}", env.id),
        &format!("delete environment {}", env.id),
    )
    .await?;
    let project = deps.projects.by_id(&env.project_id).await?;
    let git = if project.is_zero() {
        let patch = json!({ "environments": { env.name.clone(): null } });
        Some(git_first(
            deps.projects
                .patch_config(
                    actor.workspace,
                    Some(&project),
                    ConfigFile::ProjectConfig,
                    account,
                    &patch,
                )
                .await?,
        )?)
    } else {
        None
    };
    // Counted again under the row's lock, in the transaction that deletes it: a new resource
    // holds the row (`FOR KEY SHARE`) until it commits, so it is counted here or it finds the
    // environment deleted (spec 022 / H01, Q-H01-9).
    let mut tx = deps.pool.begin().await.map_err(store::pg)?;
    if !store::lock_environment(&mut tx, &env.id).await? {
        return Err(OneError::not_found("environment"));
    }
    let held = store::resources_in(&mut tx, &env.id).await?;
    if held > 0 {
        let git_note = if git.is_some() {
            " (its ever.yml entry is already removed; delete it again once it is empty)"
        } else {
            ""
        };
        return Err(OneError::Conflict(format!(
            "not-empty: `{}` still holds {held} resource(s); delete them first{git_note}",
            env.name
        )));
    }
    store::delete_environment(&mut tx, &env.id).await?;
    publish(
        &mut tx,
        actor.workspace,
        "environment.deleted",
        environment_event(&env),
    )
    .await?;
    audit(
        &mut tx,
        &actor.principal,
        actor.workspace,
        "environment.deleted",
        &env.id,
        json!({ "project": project.slug, "name": env.name, "git": git }),
    )
    .await?;
    tx.commit().await.map_err(store::pg)?;
    Ok((env, git))
}

// ── resources ───────────────────────────────────────────────────────────────

async fn resource(
    conn: &mut PgConnection,
    workspace: WorkspaceId,
    id: &str,
    lock: bool,
) -> Result<Resource, OneError> {
    if !ever_one_resources_api::ids::is_id(id, ever_one_resources_api::ids::RESOURCE) {
        return Err(OneError::not_found("resource"));
    }
    store::resource_by_id(conn, workspace, id, lock)
        .await?
        .ok_or_else(|| OneError::not_found("resource"))
}

pub(crate) async fn get_resource(
    deps: &Deps,
    actor: &Actor,
    id: &str,
) -> Result<Resource, OneError> {
    let mut conn = deps.pool.acquire().await.map_err(store::pg)?;
    resource(&mut conn, actor.workspace, id, false).await
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ListResources {
    pub(crate) project: String,
    #[serde(default)]
    pub(crate) environment: Option<String>,
    #[serde(default)]
    pub(crate) kind: Option<String>,
    /// A label selector: `team=web,tier`.
    #[serde(default)]
    pub(crate) labels: Option<String>,
    /// Tombstones instead of live resources.
    #[serde(default)]
    pub(crate) deleted: bool,
    #[serde(default)]
    pub(crate) limit: Option<i64>,
    /// The per-ref instances of one ref (`pr:42`; spec 033 / H12) instead of base resources.
    #[serde(default)]
    pub(crate) ref_key: Option<String>,
    /// Base resources and every per-ref instance.
    #[serde(default)]
    pub(crate) instances: bool,
}

pub(crate) async fn list_resources(
    deps: &Deps,
    actor: &Actor,
    input: ListResources,
) -> Result<Vec<Resource>, OneError> {
    let project = project(deps, actor.workspace, &input.project).await?;
    let selector = input
        .labels
        .as_deref()
        .map(Selector::parse)
        .transpose()
        .map_err(OneError::invalid)?;
    let mut conn = deps.pool.acquire().await.map_err(store::pg)?;
    let environment_id = match input.environment.as_deref() {
        Some(name) => Some(
            store::environment_by_name(&mut conn, actor.workspace, &project.id, name)
                .await?
                .ok_or_else(|| OneError::not_found("environment"))?
                .id,
        ),
        None => None,
    };
    store::resources(
        &mut conn,
        actor.workspace,
        &ResourceFilter {
            project_id: Some(&project.id),
            environment_id: environment_id.as_deref(),
            kind: input.kind.as_deref(),
            labels: selector.as_ref(),
            deleted: input.deleted,
            limit: input.limit.unwrap_or(LIST_LIMIT).clamp(1, LIST_LIMIT),
            refs: match (input.ref_key.as_deref(), input.instances) {
                (Some(key), _) => store::Refs::Of(key),
                (None, true) => store::Refs::All,
                (None, false) => store::Refs::Base,
            },
        },
    )
    .await
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CreateResource {
    /// Makes the call happen once (spec 083): the same key in the workspace answers the
    /// resource it made, for 30 days.
    #[serde(default)]
    pub(crate) request_key: Option<String>,
    pub(crate) project: String,
    pub(crate) environment: String,
    pub(crate) kind: String,
    pub(crate) name: String,
    #[serde(default = "empty_object")]
    pub(crate) spec: Value,
    #[serde(default)]
    pub(crate) placement: Option<Value>,
    #[serde(default)]
    pub(crate) labels: Option<Labels>,
    #[serde(default)]
    pub(crate) prevent_destroy: Option<bool>,
}

fn empty_object() -> Value {
    json!({})
}

/// Resources of a kind managed elsewhere (spec 080 / H59: an adopted thing, operated where it
/// runs) are made, changed and removed only by the plugin that registered the kind, through the
/// `Resources` slot: a person's create, spec change, protection, move, clone, import, delete or
/// restore is refused. Labels stay the person's. A kind no plugin registers now (its plugin is off) is not
/// known to be managed elsewhere, so its resources can be cleaned up like any other.
fn not_managed_elsewhere(deps: &Deps, kind: &str) -> Result<(), OneError> {
    if deps.kinds.is_managed_elsewhere(kind) {
        return Err(OneError::Conflict(format!(
            "managed-elsewhere: a resource of kind `{kind}` stands for something that runs \
             outside Ever One's deploys; the plugin that registered the kind makes, changes and \
             removes it"
        )));
    }
    Ok(())
}

/// Checks a spec against its kind's schema (fail closed: an unknown kind is refused), then asks
/// the installed spec checks (spec 029 / H08: a source's connection must be the workspace's).
async fn check_spec(
    deps: &Deps,
    actor: &Actor,
    kind: &str,
    spec: &Value,
    previous: Option<&Value>,
) -> Result<(), OneError> {
    match deps.kinds.validate(kind, spec) {
        None => {
            return Err(OneError::invalid(format!(
                "unknown-kind: no plugin of this platform registers the kind `{kind}` (installed: {})",
                deps.kinds.ids().join(", ")
            )));
        }
        Some(problems) if !problems.is_empty() => {
            return Err(OneError::invalid(format!(
                "invalid-spec: {}",
                problems_text(&problems)
            )));
        }
        Some(_) => {}
    }
    let problems = deps
        .spec_checks
        .check(ever_one_resources_api::slots::SpecCheckRequest {
            workspace: actor.workspace,
            principal: &actor.principal,
            kind,
            spec,
            previous,
        })
        .await?;
    if problems.is_empty() {
        Ok(())
    } else {
        Err(OneError::invalid(format!(
            "invalid-spec: {}",
            problems_text(&problems)
        )))
    }
}

/// What a resource's placement is checked for: the resource itself, so the target's capabilities
/// can be held against what its workload needs.
struct Placed<'a> {
    project_id: &'a str,
    environment: &'a str,
    /// The environment's id, for the `volume` resources the workload mounts.
    environment_id: &'a str,
    /// The per-ref instance's ref (spec 033 / H12), or empty: an instance mounts its own ref's
    /// volumes.
    ref_key: &'a str,
    environment_kind: EnvironmentKind,
    kind: &'a str,
    name: &'a str,
    spec: &'a Value,
}

/// Stands in for every reference, so a spec compiles at write time whatever its image or outputs
/// name: a tag resolves to a digest of zeros and an output to a secret of its address. Only what
/// never depends on a reference (its volumes) is read from what this compiles.
struct StandIn;

impl Resolver for StandIn {
    fn image(&self, reference: &str) -> Option<ever_one_deploy_api::workload::ImageRef> {
        NoReferences.image(reference).or_else(|| {
            let (registry, repository) = reference.split_once('/').unwrap_or(("", reference));
            Some(ever_one_deploy_api::workload::ImageRef {
                registry: registry.to_owned(),
                repository: repository.to_owned(),
                digest: format!("sha256:{}", "0".repeat(64)),
            })
        })
    }

    fn output(
        &self,
        resource: &str,
        output: &str,
    ) -> Option<ever_one_deploy_api::workload::SecretRef> {
        Some(ever_one_deploy_api::workload::SecretRef {
            name: format!("{resource}.{output}"),
            pinned: Vec::new(),
        })
    }
}

/// Checks a placement's shape and asks the `Placement` slot (spec H03) about it. The resource's
/// workload goes with the question when its kind compiles one from the spec as it stands. Once
/// the validator accepts it, every `PlacementChecks` check sees it with the spec (spec 035 / H14
/// decision 9: a database's licence).
async fn check_placement(
    deps: &Deps,
    actor: &Actor,
    placed: &Placed<'_>,
    placement: Option<&Value>,
    already: bool,
) -> Result<Option<Value>, OneError> {
    let Some(value) = placement.filter(|v| !v.is_null()) else {
        return Ok(None);
    };
    let parsed = PlacementSpec::parse(value).map_err(OneError::invalid)?;
    let cx = ever_one_resources_api::kinds::EnvCtx {
        workspace: actor.workspace,
        project_id: placed.project_id,
        environment: placed.environment,
        environment_kind: placed.environment_kind,
        resource: placed.name,
        cluster_namespace: None,
    };
    let compile = |refs: &dyn Resolver| deps.kinds.compile(placed.kind, placed.spec, &cx, refs);
    let workload = match compile(&NoReferences) {
        Some(Ok(workload)) => Some(workload),
        // An image named by tag resolves only at release time, so nothing is held against the
        // target now (spec H03). Volumes never depend on a reference, though (spec 034 / H13): with
        // every reference stood in for, a volume's problem is refused now, and a workload that
        // mounts a host path is checked for that right and capability whatever its image.
        Some(Err(_)) => match compile(&StandIn) {
            Some(Ok(workload)) => workload
                .volumes
                .iter()
                .any(|v| v.kind == ever_one_deploy_api::workload::VolumeKind::Bind)
                .then_some(workload),
            Some(Err(problems)) => {
                let volumes: Vec<Problem> = problems
                    .into_iter()
                    .filter(|p| p.pointer.starts_with("/volumes/"))
                    .collect();
                if !volumes.is_empty() {
                    return Err(OneError::invalid(format!(
                        "invalid-spec: {}",
                        problems_text(&volumes)
                    )));
                }
                None
            }
            None => None,
        },
        None => None,
    };
    let problems = deps
        .placement
        .validate(PlacementRequest {
            workspace: actor.workspace,
            principal: &actor.principal,
            kind: placed.kind,
            environment: placed.environment,
            placement: &parsed,
            workload: workload.as_ref(),
            placed: already,
        })
        .await?;
    let problems = if problems.is_empty() {
        deps.placement_checks
            .check(ever_one_resources_api::slots::PlacementCheckRequest {
                workspace: actor.workspace,
                principal: &actor.principal,
                kind: placed.kind,
                spec: placed.spec,
                placement: &parsed,
                placed: already,
            })
            .await?
    } else {
        problems
    };
    if !problems.is_empty() {
        return Err(OneError::invalid(format!(
            "invalid-placement: {}",
            problems_text(&problems)
        )));
    }
    if let Some(problem) = volume_locality(deps, actor, placed, &cx, &parsed.target).await? {
        return Err(OneError::invalid(format!("invalid-placement: {problem}")));
    }
    serde_json::to_value(parsed)
        .map(Some)
        .map_err(OneError::internal)
}

/// Where the `volume` resources a workload mounts live, against `target` (spec 034 / H13
/// decision 4, A-H13-11): a consumer runs on the target its volume is placed on, the
/// only one that holds its data. Checked here so the refusal comes when the placement is written,
/// and again by every release ([`crate::volume_refs`]), which also covers a spec that does not
/// compile yet and a volume placed after its consumer.
async fn volume_locality(
    deps: &Deps,
    actor: &Actor,
    placed: &Placed<'_>,
    cx: &ever_one_resources_api::kinds::EnvCtx<'_>,
    target: &str,
) -> Result<Option<String>, OneError> {
    let Some(Ok(workload)) = deps.kinds.compile(placed.kind, placed.spec, cx, &StandIn) else {
        return Ok(None);
    };
    let wanted: Vec<(&str, &str)> = workload
        .volumes
        .iter()
        .filter(|v| v.kind == ever_one_deploy_api::workload::VolumeKind::Named)
        .filter_map(|v| Some((v.name.as_str(), v.resource.as_deref()?)))
        .collect();
    if wanted.is_empty() {
        return Ok(None);
    }
    let mut conn = deps.pool.acquire().await.map_err(store::pg)?;
    let volumes = store::resources(
        &mut conn,
        actor.workspace,
        &ResourceFilter {
            environment_id: Some(placed.environment_id),
            kind: Some(crate::volume_refs::VOLUME_KIND),
            limit: 5_000,
            refs: if placed.ref_key.is_empty() {
                store::Refs::Base
            } else {
                store::Refs::Of(placed.ref_key)
            },
            ..ResourceFilter::default()
        },
    )
    .await?;
    Ok(wanted.into_iter().find_map(|(name, resource)| {
        let volume = volumes.iter().find(|v| v.name == resource)?;
        crate::volume_refs::elsewhere(name, resource, volume.placement.as_ref(), target)
    }))
}

/// The resource a live request key of this caller made for this request (spec 083); a key
/// whose resource is gone is refused rather than reused, and one the caller used for another
/// request is `request-key-mismatch`. Another caller's key of the same
/// name is theirs.
async fn keyed_resource(
    deps: &Deps,
    actor: &Actor,
    claim: &Claim,
) -> Result<Option<Resource>, OneError> {
    let mut conn = deps.pool.acquire().await.map_err(store::pg)?;
    let Some(id) = crate::request_keys::find(&mut conn, actor.workspace, claim).await? else {
        return Ok(None);
    };
    store::resource_by_id(&mut conn, actor.workspace, &id, false)
        .await?
        .map(Some)
        .ok_or_else(|| {
            OneError::Conflict(
                "request-key-used: the resource this key made is gone; use another key".into(),
            )
        })
}

/// The environment a live request key of the workspace made for this caller and request.
async fn keyed_environment(
    deps: &Deps,
    actor: &Actor,
    claim: &Claim,
) -> Result<Option<Environment>, OneError> {
    let mut conn = deps.pool.acquire().await.map_err(store::pg)?;
    let Some(id) = crate::request_keys::find(&mut conn, actor.workspace, claim).await? else {
        return Ok(None);
    };
    store::environment_by_id(&mut conn, actor.workspace, &id)
        .await?
        .map(Some)
        .ok_or_else(|| {
            OneError::Conflict(
                "request-key-used: the environment this key made is gone; use another key".into(),
            )
        })
}

pub(crate) async fn create_resource(
    deps: &Deps,
    actor: &Actor,
    input: CreateResource,
) -> Result<Resource, OneError> {
    not_managed_elsewhere(deps, &input.kind)?;
    let claim = Claim::of(
        input.request_key.as_deref(),
        &actor.principal,
        "resources.create",
        &serde_json::to_value(&input).map_err(OneError::internal)?,
        &[],
    )?;
    if let Some(claim) = &claim
        && let Some(made) = keyed_resource(deps, actor, claim).await?
    {
        return Ok(made);
    }
    let project = project(deps, actor.workspace, &input.project).await?;
    let env = {
        let mut conn = deps.pool.acquire().await.map_err(store::pg)?;
        store::environment_by_name(&mut conn, actor.workspace, &project.id, &input.environment)
            .await?
            .ok_or_else(|| OneError::not_found("environment"))?
    };
    insert_checked(
        deps,
        actor,
        &project,
        &env,
        &input.kind,
        input.name.trim(),
        &input.spec,
        input.placement.as_ref().or(env.default_placement.as_ref()),
        &input.labels.unwrap_or_default(),
        input.prevent_destroy,
        "resource.created",
        json!({}),
        claim.as_ref(),
    )
    .await
}

/// Validates and inserts a resource, with its event and audit entry.
#[allow(
    clippy::too_many_arguments,
    reason = "the envelope's fields, checked once"
)]
async fn insert_checked(
    deps: &Deps,
    actor: &Actor,
    project: &ProjectRef,
    env: &Environment,
    kind: &str,
    name: &str,
    spec: &Value,
    placement: Option<&Value>,
    wanted_labels: &Labels,
    prevent_destroy: Option<bool>,
    event: &str,
    extra: Value,
    claim: Option<&Claim>,
) -> Result<Resource, OneError> {
    if !valid_resource_name(name) {
        return Err(OneError::invalid(
            "invalid-input: a resource name matches [a-z][a-z0-9-]{0,40}",
        ));
    }
    check_spec(deps, actor, kind, spec, None).await?;
    let placement = check_placement(
        deps,
        actor,
        &Placed {
            project_id: &project.id,
            environment: &env.name,
            environment_id: &env.id,
            ref_key: "",
            environment_kind: EnvironmentKind::of_name(&env.name),
            kind,
            name,
            spec,
        },
        placement,
        false,
    )
    .await?;
    let labels =
        labels::apply_user_write(&Labels::new(), wanted_labels).map_err(OneError::invalid)?;
    insert_row(
        deps,
        actor,
        project,
        env,
        kind,
        name,
        spec,
        placement.as_ref(),
        &labels,
        prevent_destroy,
        event,
        extra,
        None,
        claim,
        None,
    )
    .await
}

/// What [`still_open`] found gone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Gone {
    /// The environment was deleted.
    Environment,
    /// The project was deleted.
    Project,
}

/// Whether a project and one of its environments may still take a live resource, asked in the
/// transaction that makes (or brings back) it, under the holds of [`store::hold_for_new`]: a
/// deletion of either that commits first is seen here, and one that comes later waits for this
/// transaction and then counts what it made. `None` when both are there.
///
/// The project is asked of its own plugin (another connection) while this transaction holds the
/// project's lock shared. The projects plugin's deletion has this plugin hold the lock
/// exclusively in a transaction of this plugin's own, then deletes its row and commits, then
/// lets go: both take this plugin's connection before the projects plugin's, never the reverse.
pub(crate) async fn still_open(
    deps: &Deps,
    tx: &mut PgConnection,
    workspace: WorkspaceId,
    project_id: &str,
    environment_id: &str,
) -> Result<Option<Gone>, OneError> {
    if !store::hold_for_new(tx, project_id, environment_id).await? {
        return Ok(Some(Gone::Environment));
    }
    match deps.projects.by_id(project_id).await {
        Ok(project) if project.workspace == workspace => Ok(None),
        Ok(_) | Err(OneError::NotFound(_)) => Ok(Some(Gone::Project)),
        Err(e) => Err(e),
    }
}

/// Refuses a new resource in an environment or project deleted since it was looked up.
pub(crate) fn refuse_gone(gone: Gone, environment: &str) -> OneError {
    match gone {
        Gone::Environment => OneError::Conflict(format!(
            "environment-deleted: `{environment}` was deleted, so nothing can be made in it"
        )),
        Gone::Project => OneError::Conflict(
            "project-deleted: the project was deleted, so nothing can be made in it".into(),
        ),
    }
}

/// Inserts an already checked resource (labels may carry system keys). A clone that asks for
/// its data (`data_copy_from`: the source's id) writes that request in the same transaction, so
/// a clone never exists without it.
#[allow(
    clippy::too_many_arguments,
    reason = "the envelope's fields, checked once"
)]
async fn insert_row(
    deps: &Deps,
    actor: &Actor,
    project: &ProjectRef,
    env: &Environment,
    kind: &str,
    name: &str,
    spec: &Value,
    placement: Option<&Value>,
    labels: &Labels,
    prevent_destroy: Option<bool>,
    event: &str,
    extra: Value,
    data_copy_from: Option<&str>,
    claim: Option<&Claim>,
    instance: Option<&store::InstanceRow<'_>>,
) -> Result<Resource, OneError> {
    let data_bearing = deps.kinds.get(kind).is_some_and(|k| k.data_bearing);
    // Decision 30: on by default for data-bearing kinds in protected environments.
    let prevent_destroy = prevent_destroy.unwrap_or(data_bearing && env.protected);
    let mut tx = deps.pool.begin().await.map_err(store::pg)?;
    // The key before the row: a concurrent call with the same key waits
    // here, then answers this resource.
    if let Some(claim) = claim
        && !crate::request_keys::claim(&mut tx, actor.workspace, claim).await?
    {
        drop(tx);
        return keyed_resource(deps, actor, claim)
            .await?
            .ok_or_else(|| OneError::internal("a request key vanished"));
    }
    // The project and environment were looked up before this transaction: deleted since?
    // (spec 022 / H01, Q-H01-9)
    if let Some(gone) = still_open(deps, &mut tx, actor.workspace, &project.id, &env.id).await? {
        return Err(refuse_gone(gone, &env.name));
    }
    let id = store::insert_resource(
        &mut tx,
        &NewResource {
            workspace: actor.workspace,
            project_id: &project.id,
            environment_id: &env.id,
            kind,
            name,
            spec,
            placement,
            labels,
            prevent_destroy,
            created_by: actor.account.map(|a| a.to_string()),
            instance,
        },
    )
    .await?
    .ok_or_else(|| {
        OneError::Conflict(format!(
            "name-taken: `{}` already has a resource `{name}`",
            env.name
        ))
    })?;
    if let Some(claim) = claim {
        crate::request_keys::fill(&mut tx, actor.workspace, claim, &id).await?;
    }
    let row = resource(&mut tx, actor.workspace, &id, false).await?;
    let mut data = resource_event(&row);
    if let (Value::Object(map), Value::Object(more)) = (&mut data, extra) {
        map.extend(more);
    }
    publish(&mut tx, actor.workspace, event, data).await?;
    let mut audited = json!({ "project": project.slug, "environment": env.name, "kind": kind,
                              "name": name, "prevent_destroy": prevent_destroy });
    // H12 decision 17: a disposable instance is recorded as such at creation.
    if let Some(i) = instance {
        audited["ref_key"] = Value::from(i.ref_key);
        audited["preview_of"] = Value::from(i.preview_of);
        audited["disposable"] = Value::from(i.disposable);
    }
    audit(
        &mut tx,
        &actor.principal,
        actor.workspace,
        event,
        &row.id,
        audited,
    )
    .await?;
    if let Some(from) = data_copy_from {
        publish(
            &mut tx,
            actor.workspace,
            "resource.data_copy_requested",
            json!({ "id": row.id, "from": from, "kind": row.kind, "project_id": row.project_id,
                    "environment_id": row.environment_id, "name": row.name }),
        )
        .await?;
        audit(
            &mut tx,
            &actor.principal,
            actor.workspace,
            "resource.data_copy_requested",
            &row.id,
            json!({ "from": from, "kind": row.kind }),
        )
        .await?;
    }
    tx.commit().await.map_err(store::pg)?;
    Ok(row)
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct UpdateResource {
    pub(crate) resource: String,
    #[serde(default)]
    pub(crate) spec: Option<Value>,
    #[serde(default)]
    pub(crate) labels: Option<Labels>,
    #[serde(default)]
    pub(crate) prevent_destroy: Option<bool>,
    /// Refuse the change unless the resource is still at this generation.
    #[serde(default)]
    pub(crate) expected_generation: Option<i64>,
}

/// A per-ref instance changes only through the `previews` plugin (spec 033 / H12 decision 2),
/// which made it from its template.
fn not_an_instance(r: &Resource) -> Result<(), OneError> {
    if r.is_instance() {
        return Err(OneError::Conflict(format!(
            "preview-instance: `{}` is a preview instance ({}); change its template, or change \
             the preview through the previews plugin",
            r.name, r.ref_key
        )));
    }
    Ok(())
}

fn live(r: &Resource) -> Result<(), OneError> {
    if r.deleted_at.is_some() {
        return Err(OneError::Conflict(
            "deleted: the resource is deleted; restore it first".into(),
        ));
    }
    Ok(())
}

pub(crate) async fn update_resource(
    deps: &Deps,
    actor: &Actor,
    input: UpdateResource,
) -> Result<Resource, OneError> {
    let mut tx = deps.pool.begin().await.map_err(store::pg)?;
    let current = resource(&mut tx, actor.workspace, &input.resource, true).await?;
    live(&current)?;
    not_an_instance(&current)?;
    if let Some(expected) = input.expected_generation
        && expected != current.generation
    {
        return Err(OneError::Conflict(format!(
            "generation-changed: the resource is at generation {}, not {expected}",
            current.generation
        )));
    }
    let spec = match &input.spec {
        Some(spec) => {
            if *spec != current.spec {
                not_managed_elsewhere(deps, &current.kind)?;
            }
            check_spec(deps, actor, &current.kind, spec, Some(&current.spec)).await?;
            spec.clone()
        }
        None => current.spec.clone(),
    };
    let current_labels = labels::from_json(&current.labels).unwrap_or_default();
    let labels = match &input.labels {
        Some(wanted) => {
            labels::apply_user_write(&current_labels, wanted).map_err(OneError::invalid)?
        }
        None => current_labels,
    };
    let prevent_destroy = input.prevent_destroy.unwrap_or(current.prevent_destroy);
    if prevent_destroy && !current.prevent_destroy {
        // Its owner removes a resource managed elsewhere (releasing an adoption): a protection
        // nobody can delete around would only make that fail.
        not_managed_elsewhere(deps, &current.kind)?;
    }
    if current.prevent_destroy && !prevent_destroy {
        // Decision 30: only a holder of `delete` on the resource clears the flag (on this
        // resource: spec 044 / H23). The environment is read through the open transaction; the
        // project directory has its own connection.
        let env = store::environment_by_id(&mut tx, actor.workspace, &current.environment_id)
            .await?
            .ok_or_else(|| OneError::not_found("resource"))?;
        let project = deps.projects.by_id(&current.project_id).await?;
        deps.tenancy
            .authorize_scoped(
                &actor.principal,
                actor.workspace,
                "resources:delete",
                &crate::scope::of_resource(&project, &env, &current),
            )
            .await?;
    }
    let bump = spec != current.spec;
    if bump && current.placement.is_some() {
        // The workload changed where it already runs: the target must be able to run the new
        // one. The workspace's policy is not applied again (it applies to the next placement).
        check_placement(
            deps,
            actor,
            &Placed {
                project_id: &current.project_id,
                environment: &current.environment,
                environment_id: &current.environment_id,
                ref_key: &current.ref_key,
                environment_kind: EnvironmentKind::of_name(&current.environment),
                kind: &current.kind,
                name: &current.name,
                spec: &spec,
            },
            current.placement.as_ref(),
            true,
        )
        .await?;
    }
    store::update_resource(
        &mut tx,
        &current.id,
        &spec,
        current.placement.as_ref(),
        &labels,
        prevent_destroy,
        bump,
    )
    .await?;
    let row = resource(&mut tx, actor.workspace, &current.id, false).await?;
    publish(
        &mut tx,
        actor.workspace,
        "resource.updated",
        resource_event(&row),
    )
    .await?;
    audit(
        &mut tx,
        &actor.principal,
        actor.workspace,
        "resource.updated",
        &row.id,
        json!({ "spec_changed": bump, "labels": row.labels, "prevent_destroy": prevent_destroy,
                "prevent_destroy_cleared": current.prevent_destroy && !prevent_destroy,
                "generation": row.generation }),
    )
    .await?;
    tx.commit().await.map_err(store::pg)?;
    Ok(row)
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct MoveResource {
    pub(crate) resource: String,
    /// The new placement (`null`: unplaced).
    pub(crate) placement: Option<Value>,
}

/// Changes where the same resource runs (decision 9). Moving a data-bearing resource that is
/// already placed is its owner's operation (specs H13, H14), so it is refused here.
pub(crate) async fn move_resource(
    deps: &Deps,
    actor: &Actor,
    input: MoveResource,
) -> Result<Resource, OneError> {
    let mut tx = deps.pool.begin().await.map_err(store::pg)?;
    let current = resource(&mut tx, actor.workspace, &input.resource, true).await?;
    live(&current)?;
    not_an_instance(&current)?;
    not_managed_elsewhere(deps, &current.kind)?;
    let placement = check_placement(
        deps,
        actor,
        &Placed {
            project_id: &current.project_id,
            environment: &current.environment,
            environment_id: &current.environment_id,
            ref_key: &current.ref_key,
            environment_kind: EnvironmentKind::of_name(&current.environment),
            kind: &current.kind,
            name: &current.name,
            spec: &current.spec,
        },
        input.placement.as_ref(),
        false,
    )
    .await?;
    let data_bearing = deps.kinds.get(&current.kind).is_none_or(|k| k.data_bearing);
    if data_bearing && current.placement.is_some() && placement != current.placement {
        return Err(OneError::Conflict(format!(
            "data-move: `{}` holds data; moving it between targets is its kind's own operation \
             (volumes: spec H13, databases: H14)",
            current.name
        )));
    }
    let bump = placement != current.placement;
    let current_labels = labels::from_json(&current.labels).unwrap_or_default();
    store::update_resource(
        &mut tx,
        &current.id,
        &current.spec,
        placement.as_ref(),
        &current_labels,
        current.prevent_destroy,
        bump,
    )
    .await?;
    let row = resource(&mut tx, actor.workspace, &current.id, false).await?;
    publish(
        &mut tx,
        actor.workspace,
        "resource.moved",
        resource_event(&row),
    )
    .await?;
    audit(
        &mut tx,
        &actor.principal,
        actor.workspace,
        "resource.moved",
        &row.id,
        json!({ "from": current.placement, "to": row.placement, "generation": row.generation }),
    )
    .await?;
    tx.commit().await.map_err(store::pg)?;
    Ok(row)
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct DeleteResource {
    pub(crate) resource: String,
    /// Confirms that a data-bearing resource may be destroyed without an export (decision 11),
    /// recorded in the audit.
    #[serde(default)]
    pub(crate) no_export: bool,
    /// The resource's name, typed again: with `no_export`, a data-bearing resource is deleted only
    /// when it matches the name exactly (amending decision 11).
    #[serde(default)]
    pub(crate) confirm: Option<String>,
}

/// Destroying a data-bearing resource without an export needs its name typed again in `confirm`,
/// compared exactly. A missing name is refused with `confirm_name_required`, another with
/// `confirm_name_mismatch`; neither says the name. A kind that holds no data, or a delete without
/// `no_export`, needs none. Whether the name was confirmed.
fn name_confirmed(
    input: &DeleteResource,
    name: &str,
    data_bearing: bool,
) -> Result<bool, OneError> {
    if !(input.no_export && data_bearing) {
        return Ok(false);
    }
    match input.confirm.as_deref() {
        None | Some("") => Err(OneError::invalid(
            "confirm_name_required: destroying a resource that holds data without an export \
             needs its name typed again in `confirm`",
        )),
        Some(typed) if typed != name => Err(OneError::invalid(
            "confirm_name_mismatch: `confirm` is not the resource's name",
        )),
        Some(_) => Ok(true),
    }
}

/// Spec 044 / H23 decision 20: a delete the environment's approval rule holds waits for
/// people. It goes ahead once the same delete (`plan`) was approved, and uses that approval up;
/// until then the caller is answered the request to wait on (409 `approval-pending`), or why the
/// delete is refused (409 `approval-refused`: a freeze, a rejection). Asked after the delete's
/// own checks, so an approval is not used on a delete that would fail anyway.
async fn approved(
    deps: &Deps,
    actor: &Actor,
    environment: &str,
    subject: String,
    plan: &str,
) -> Result<(), OneError> {
    use ever_one_deploy_api::approvals::{ActionDecision, ActionQuery};
    use sha2::{Digest, Sha256};
    let mut query = ActionQuery::new(actor.workspace, environment, "delete", subject);
    query.plan_hash = Some(hex::encode(Sha256::digest(plan.as_bytes())));
    query.actor = actor.account;
    match deps.approvals.require(&query).await? {
        ActionDecision::Allow => Ok(()),
        ActionDecision::Deny { reason } => {
            Err(OneError::Conflict(format!("approval-refused: {reason}")))
        }
        ActionDecision::Pending { request_id } => Err(OneError::Conflict(format!(
            "approval-pending: the environment's rule asks for approval; request `{request_id}` \
             waits for it, and the same delete goes ahead once it is approved"
        ))),
    }
}

/// Tombstones a resource for the grace period (decision 11). A resource with `prevent_destroy`
/// is refused (`prevent_destroy_set`, decision 30).
pub(crate) async fn delete_resource(
    deps: &Deps,
    actor: &Actor,
    input: DeleteResource,
) -> Result<Resource, OneError> {
    let mut tx = deps.pool.begin().await.map_err(store::pg)?;
    let current = resource(&mut tx, actor.workspace, &input.resource, true).await?;
    live(&current)?;
    not_an_instance(&current)?;
    not_managed_elsewhere(deps, &current.kind)?;
    if current.prevent_destroy {
        return Err(OneError::Conflict(format!(
            "prevent_destroy_set: `{}` has prevent_destroy; a holder of resources:delete clears \
             it first",
            current.name
        )));
    }
    // An unknown kind holds data: never destroyed on a guess (as the purge reads it).
    let data_bearing = deps.kinds.get(&current.kind).is_none_or(|k| k.data_bearing);
    let name_confirmed = name_confirmed(&input, &current.name, data_bearing)?;
    approved(
        deps,
        actor,
        &current.environment_id,
        format!("resource:{}", current.id),
        &format!(
            "delete resource {} no_export={}",
            current.id, input.no_export
        ),
    )
    .await?;
    let confirmed = input.no_export.then(|| {
        json!({
            "by": actor.account.map(|a| a.to_string()),
            "at": rfc3339(OffsetDateTime::now_utc()),
            "name_confirmed": name_confirmed,
        })
    });
    store::tombstone_resource(&mut tx, &current.id, GRACE_DAYS, confirmed.as_ref()).await?;
    let row = resource(&mut tx, actor.workspace, &current.id, false).await?;
    publish(
        &mut tx,
        actor.workspace,
        "resource.deleted",
        resource_event(&row),
    )
    .await?;
    audit(
        &mut tx,
        &actor.principal,
        actor.workspace,
        "resource.deleted",
        &row.id,
        json!({ "name": row.name, "kind": row.kind, "no_export": input.no_export,
                "name_confirmed": name_confirmed,
                "purge_after": row.purge_after.map(rfc3339) }),
    )
    .await?;
    tx.commit().await.map_err(store::pg)?;
    Ok(row)
}

/// Brings a tombstone back with the same id, within the grace period.
pub(crate) async fn restore_resource(
    deps: &Deps,
    actor: &Actor,
    id: &str,
) -> Result<Resource, OneError> {
    let mut tx = deps.pool.begin().await.map_err(store::pg)?;
    let current = resource(&mut tx, actor.workspace, id, true).await?;
    if current.deleted_at.is_none() {
        return Err(OneError::Conflict(
            "not-deleted: the resource is not deleted".into(),
        ));
    }
    // Its owner removed it (an adoption released): only the owner makes it again.
    not_managed_elsewhere(deps, &current.kind)?;
    not_an_instance(&current)?;
    if current
        .purge_after
        .is_some_and(|at| at <= OffsetDateTime::now_utc())
    {
        return Err(OneError::Conflict(
            "grace-period-over: the resource is past its grace period and is being purged".into(),
        ));
    }
    // Its environment, or its project, may have been deleted since (one that holds only
    // tombstones can be): asked under the same holds as a new resource.
    match still_open(
        deps,
        &mut tx,
        actor.workspace,
        &current.project_id,
        &current.environment_id,
    )
    .await?
    {
        None => {}
        Some(Gone::Environment) => {
            return Err(OneError::Conflict(format!(
                "environment-deleted: `{}` no longer exists, so the resource cannot come back",
                current.environment
            )));
        }
        Some(Gone::Project) => {
            return Err(OneError::Conflict(
                "project-deleted: its project no longer exists, so the resource cannot come back"
                    .into(),
            ));
        }
    }
    if !store::restore_resource(&mut tx, &current.id).await? {
        return Err(OneError::Conflict(format!(
            "name-taken: `{}` has a new resource called `{}`",
            current.environment, current.name
        )));
    }
    let row = resource(&mut tx, actor.workspace, &current.id, false).await?;
    publish(
        &mut tx,
        actor.workspace,
        "resource.restored",
        resource_event(&row),
    )
    .await?;
    audit(
        &mut tx,
        &actor.principal,
        actor.workspace,
        "resource.restored",
        &row.id,
        json!({ "name": row.name }),
    )
    .await?;
    tx.commit().await.map_err(store::pg)?;
    Ok(row)
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CloneResource {
    pub(crate) resource: String,
    #[serde(default)]
    pub(crate) to_environment: Option<String>,
    #[serde(default)]
    pub(crate) to_project: Option<String>,
    #[serde(default)]
    pub(crate) name: Option<String>,
    /// Also copy the data (a volume's contents, a database): asks the kind's owner to run its
    /// copy program (specs H13, H14, H29); the clone itself never holds data.
    #[serde(default)]
    pub(crate) data: bool,
}

/// The system label a clone carries.
pub(crate) const CLONED_FROM: &str = "ever.cloned-from";

/// Creates a new resource with the same spec, placement and variable references (decision 8a):
/// never secret values (a spec holds references only), never data.
pub(crate) async fn clone_resource(
    deps: &Deps,
    actor: &Actor,
    input: CloneResource,
) -> Result<Resource, OneError> {
    let source = get_resource(deps, actor, &input.resource).await?;
    live(&source)?;
    not_an_instance(&source)?;
    not_managed_elsewhere(deps, &source.kind)?;
    let source_project = deps.projects.by_id(&source.project_id).await?;
    let project = match input.to_project.as_deref() {
        Some(slug) => project(deps, actor.workspace, slug).await?,
        None => source_project,
    };
    let env_name = input
        .to_environment
        .as_deref()
        .unwrap_or(&source.environment);
    let env = {
        let mut conn = deps.pool.acquire().await.map_err(store::pg)?;
        store::environment_by_name(&mut conn, actor.workspace, &project.id, env_name)
            .await?
            .ok_or_else(|| OneError::not_found("environment"))?
    };
    // The action checked `resources:write` on the source; the copy needs it where it lands
    // (spec 044 / H23), with the copy's kind and labels.
    deps.tenancy
        .authorize_scoped(
            &actor.principal,
            actor.workspace,
            "resources:write",
            &ever_one_core::AccessScope {
                kind: Some(source.kind.clone()),
                labels: labels::from_json(&source.labels).unwrap_or_default(),
                ..crate::scope::of_environment(&project, &env)
            },
        )
        .await?;
    let name = input
        .name
        .as_deref()
        .unwrap_or(&source.name)
        .trim()
        .to_owned();
    if !valid_resource_name(&name) {
        return Err(OneError::invalid(
            "invalid-input: a resource name matches [a-z][a-z0-9-]{0,40}",
        ));
    }
    check_spec(deps, actor, &source.kind, &source.spec, None).await?;
    let placement = check_placement(
        deps,
        actor,
        &Placed {
            project_id: &project.id,
            environment: &env.name,
            environment_id: &env.id,
            ref_key: "",
            environment_kind: EnvironmentKind::of_name(&env.name),
            kind: &source.kind,
            name: &name,
            spec: &source.spec,
        },
        source.placement.as_ref(),
        false,
    )
    .await?;
    // The person's labels, and the system's note of where it came from.
    let mut labels: Labels = labels::from_json(&source.labels)
        .unwrap_or_default()
        .into_iter()
        .filter(|(k, _)| !labels::is_system(k))
        .collect();
    labels.insert(CLONED_FROM.to_owned(), source.id.clone());
    labels::check(&labels).map_err(OneError::invalid)?;
    let row = insert_row(
        deps,
        actor,
        &project,
        &env,
        &source.kind,
        &name,
        &source.spec,
        placement.as_ref(),
        &labels,
        None,
        "resource.cloned",
        json!({ "from": source.id, "data": input.data }),
        input.data.then_some(source.id.as_str()),
        None,
        None,
    )
    .await?;
    Ok(row)
}

// ── purge ───────────────────────────────────────────────────────────────────

/// What a purge pass did.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct PurgeReport {
    /// Purged and archived.
    pub(crate) purged: usize,
    /// Kept: placed (the destroy program of spec H02 owns those).
    pub(crate) placed: usize,
    /// Kept: data-bearing with neither an export nor a recorded "no export" confirmation.
    pub(crate) waiting_for_export: usize,
    /// Failed (logged with the row's id and kind) and tried again after [`PURGE_RETRY`].
    pub(crate) failed: usize,
}

/// How many purgeable tombstones one read takes.
const PURGE_BATCH: i64 = 200;

/// A pass ends after this many tombstones (purged or failed); the next pass goes on.
const PURGE_PASS: usize = 2_000;

/// A tombstone whose purge failed is tried again this much later, behind the others.
pub(crate) const PURGE_RETRY: &str = "1 hour";

/// Purges tombstones past their grace period: each writes its archive snapshot and goes, in its
/// own transaction (decision 11a). Until spec H02's destroy program exists only resources that
/// were never placed are purged, and a data-bearing one only with a recorded confirmation.
///
/// The read takes only tombstones a pass can purge, oldest first, so tombstones it keeps (placed,
/// or waiting for an export) never fill the batch ahead of the rest. One that fails is logged,
/// counted and tried again after [`PURGE_RETRY`], and the pass goes on with the others; a pass
/// reads batch after batch until none is due, up to [`PURGE_PASS`].
pub(crate) async fn purge(deps: &Deps) -> Result<PurgeReport, OneError> {
    // An unknown kind is data-bearing: never destroyed on a guess.
    let destroyable: Vec<&str> = deps
        .kinds
        .ids()
        .into_iter()
        .filter(|id| deps.kinds.get(id).is_some_and(|k| !k.data_bearing))
        .collect();
    let mut out = {
        let mut conn = deps.pool.acquire().await.map_err(store::pg)?;
        let (placed, waiting_for_export) = store::purge_kept(&mut conn, &destroyable).await?;
        PurgeReport {
            placed,
            waiting_for_export,
            ..PurgeReport::default()
        }
    };
    while out.purged + out.failed < PURGE_PASS {
        let due = {
            let mut conn = deps.pool.acquire().await.map_err(store::pg)?;
            store::purge_due(&mut conn, &destroyable, PURGE_BATCH).await?
        };
        let read = due.len();
        let before = out.purged + out.failed;
        for r in due {
            match purge_one(deps, &r).await {
                Ok(true) => out.purged += 1,
                Ok(false) => {}
                Err(e) => {
                    tracing::warn!(
                        resource = %r.id,
                        kind = %r.kind,
                        error = %e,
                        "resources: a tombstone did not purge; it is tried again later"
                    );
                    out.failed += 1;
                    store::purge_later(&deps.pool, &r.id, PURGE_RETRY).await?;
                }
            }
        }
        // A short batch was the last; one that changed nothing (each row restored or gone
        // meanwhile) is not read again in this pass.
        if read < usize::try_from(PURGE_BATCH).unwrap_or(usize::MAX)
            || out.purged + out.failed == before
        {
            break;
        }
    }
    Ok(out)
}

/// Purges one tombstone in its own transaction: `false` when a restore won the race or it is
/// gone, or it is not purgeable after all.
async fn purge_one(deps: &Deps, r: &Resource) -> Result<bool, OneError> {
    let workspace: WorkspaceId = r
        .workspace_id
        .parse()
        .map_err(|_| OneError::internal("a resource's workspace id"))?;
    let mut tx = deps.pool.begin().await.map_err(store::pg)?;
    // Re-read under a lock: a restore may have won the race.
    let Some(locked) = store::resource_by_id(&mut tx, workspace, &r.id, true).await? else {
        return Ok(false);
    };
    let data_bearing = deps.kinds.get(&locked.kind).is_none_or(|k| k.data_bearing);
    if locked.deleted_at.is_none()
        || locked.placement.is_some()
        || (data_bearing && locked.destroy_confirmed.is_none())
    {
        tx.rollback().await.map_err(store::pg)?;
        return Ok(false);
    }
    // Rolled back here on a failure, not left to the pool: the row lock and the transaction go
    // at once.
    if let Err(e) = purge_row(&mut tx, workspace, &locked).await {
        let _ = tx.rollback().await;
        return Err(e);
    }
    tx.commit().await.map_err(store::pg)?;
    Ok(true)
}

/// Archives a locked tombstone's definition and deletes it with its releases, in the caller's
/// transaction.
async fn purge_row(
    tx: &mut PgConnection,
    workspace: WorkspaceId,
    locked: &Resource,
) -> Result<(), OneError> {
    let snapshot = json!({
        "resource": serde_json::to_value(locked).map_err(OneError::internal)?,
        "workspace_id": locked.workspace_id,
        "releases": store::releases_snapshot(&mut *tx, &locked.id).await?,
    });
    store::delete_releases(&mut *tx, &locked.id).await?;
    store::archive(
        &mut *tx,
        &locked.id,
        &locked.workspace_id,
        "resource",
        &snapshot,
    )
    .await?;
    store::delete_resource_row(&mut *tx, &locked.id).await?;
    publish(
        &mut *tx,
        workspace,
        "resource.purged",
        resource_event(locked),
    )
    .await?;
    audit(
        &mut *tx,
        &Principal::System,
        workspace,
        "resource.purged",
        &locked.id,
        json!({ "name": locked.name, "kind": locked.kind, "archived": true }),
    )
    .await
}

// ── per-ref instances (spec 033 / H12 decision 2) ───────────────────────────

/// The environment a project's per-ref instances live in (H01 decision 6).
const PREVIEW_ENVIRONMENT: &str = "preview";

/// Creates the per-ref instance of a template, or answers the one that exists: the template's
/// kind, name, spec and user labels in the project's `preview` environment, placed by that
/// environment's default placement (else the template's), under the ref's key.
pub(crate) async fn create_instance(
    deps: &Deps,
    request: ever_one_resources_api::slots::InstanceRequest,
) -> Result<String, OneError> {
    let ref_key = request.ref_key.as_str();
    if ever_one_deploy_api::PreviewRef::from_key(ref_key).is_none() {
        return Err(OneError::invalid(format!(
            "invalid-ref: `{ref_key}` is not a ref key (pr:42, branch:feature/x)"
        )));
    }
    let (actor, mut template, project, env) = instance_parts(deps, &request).await?;
    if let Some(patch) = &request.overrides {
        merge_patch(&mut template.spec, patch);
    }
    if let Some(found) = instance_named(deps, &actor, &env, &template.name, ref_key).await? {
        same_template(&found, &template)?;
        return still_untrusted(deps, &found, request.untrusted).await;
    }
    check_spec(deps, &actor, &template.kind, &template.spec, None).await?;
    let placement = check_placement(
        deps,
        &actor,
        &Placed {
            project_id: &project.id,
            environment: &env.name,
            environment_id: &env.id,
            ref_key,
            environment_kind: EnvironmentKind::of_name(&env.name),
            kind: &template.kind,
            name: &template.name,
            spec: &template.spec,
        },
        env.default_placement
            .as_ref()
            .or(template.placement.as_ref()),
        false,
    )
    .await?;
    let labels: Labels = labels::from_json(&template.labels)
        .unwrap_or_default()
        .into_iter()
        .filter(|(k, _)| !labels::is_system(k))
        .collect();
    let row = store::InstanceRow {
        ref_key,
        preview_of: &template.id,
        expires_at: request.expires_at,
        disposable: request.disposable,
        untrusted: request.untrusted,
    };
    let made = insert_row(
        deps,
        &actor,
        &project,
        &env,
        &template.kind,
        &template.name,
        &template.spec,
        placement.as_ref(),
        &labels,
        Some(false),
        "resource.created",
        json!({}),
        None,
        None,
        Some(&row),
    )
    .await;
    match made {
        Ok(r) => Ok(r.id),
        // A concurrent request for the same instance won: answer what it made.
        Err(OneError::Conflict(why)) => {
            match instance_named(deps, &actor, &env, &template.name, ref_key).await? {
                Some(found) => {
                    same_template(&found, &template)?;
                    still_untrusted(deps, &found, request.untrusted).await
                }
                None => Err(OneError::Conflict(why)),
            }
        }
        Err(e) => Err(e),
    }
}

/// Who asks for an instance, its template, the template's project and that project's `preview`
/// environment: a member (or the platform) asking about a live base resource of the workspace
/// outside the preview environment.
async fn instance_parts(
    deps: &Deps,
    request: &ever_one_resources_api::slots::InstanceRequest,
) -> Result<(Actor, Resource, ProjectRef, Environment), OneError> {
    let actor = Actor {
        account: request.principal.account(),
        principal: request.principal.clone(),
        workspace: request.workspace,
    };
    if !matches!(actor.principal, Principal::System)
        && deps
            .tenancy
            .effective_permissions(&actor.principal, actor.workspace)
            .await?
            .is_none()
    {
        return Err(OneError::forbidden(
            "not-a-member: who asks is not a member of this workspace",
        ));
    }
    let template = {
        let mut conn = deps.pool.acquire().await.map_err(store::pg)?;
        store::resource_by_id(&mut conn, actor.workspace, &request.base, false).await?
    }
    .filter(|r| r.deleted_at.is_none() && !r.is_instance())
    .ok_or_else(|| OneError::not_found("template resource"))?;
    not_managed_elsewhere(deps, &template.kind)?;
    let project = deps.projects.by_id(&template.project_id).await?;
    let env = {
        let mut conn = deps.pool.acquire().await.map_err(store::pg)?;
        store::ensure_builtins(&mut conn, std::slice::from_ref(&project)).await?;
        store::environment_by_name(&mut conn, actor.workspace, &project.id, PREVIEW_ENVIRONMENT)
            .await?
            .ok_or_else(|| OneError::not_found("the project's preview environment"))?
    };
    if template.environment_id == env.id {
        return Err(OneError::invalid(
            "preview-base: a resource of the preview environment is shared by its previews, not \
             copied into them",
        ));
    }
    Ok((actor, template, project, env))
}

/// RFC 7386: `patch`'s objects merge into `target`'s, a `null` removes the key, anything else
/// replaces it.
pub(crate) fn merge_patch(target: &mut Value, patch: &Value) {
    let Value::Object(patch) = patch else {
        patch.clone_into(target);
        return;
    };
    if !target.is_object() {
        *target = Value::Object(serde_json::Map::new());
    }
    if let Value::Object(map) = target {
        for (key, value) in patch {
            if value.is_null() {
                map.remove(key);
            } else {
                merge_patch(map.entry(key.clone()).or_insert(Value::Null), value);
            }
        }
    }
}

/// The live resource of `env` named `name` at `ref_key`.
async fn instance_named(
    deps: &Deps,
    actor: &Actor,
    env: &Environment,
    name: &str,
    ref_key: &str,
) -> Result<Option<Resource>, OneError> {
    let mut conn = deps.pool.acquire().await.map_err(store::pg)?;
    store::resource_by_name_at(&mut conn, actor.workspace, &env.id, name, ref_key).await
}

/// An existing instance's id, marked untrusted when this request is for an untrusted head
/// (decision 11). A mark is never taken away: a head trusted later still deploys without secrets
/// until its preview is destroyed.
async fn still_untrusted(
    deps: &Deps,
    found: &Resource,
    untrusted: bool,
) -> Result<String, OneError> {
    if untrusted && !found.untrusted {
        let mut conn = deps.pool.acquire().await.map_err(store::pg)?;
        store::mark_untrusted(&mut conn, &found.id).await?;
    }
    Ok(found.id.clone())
}

/// The id of an existing instance, when `template` made it.
fn same_template(found: &Resource, template: &Resource) -> Result<String, OneError> {
    if found.preview_of.as_deref() == Some(template.id.as_str()) {
        Ok(found.id.clone())
    } else {
        Err(OneError::Conflict(format!(
            "name-taken: the preview `{}` has a `{}` made from another resource",
            found.ref_key, found.name
        )))
    }
}

/// Removes a per-ref instance and purges its row at once (its definition archived, its
/// releases deleted), audited as the platform's: the `previews` plugin removed its workload
/// first. One that is gone already is not an error.
pub(crate) async fn remove_instance(deps: &Deps, id: &str) -> Result<(), OneError> {
    let mut tx = deps.pool.begin().await.map_err(store::pg)?;
    let Some(found) = store::resource_by_id_anywhere(&mut tx, id).await? else {
        return Ok(());
    };
    if !found.is_instance() {
        return Err(OneError::Conflict(format!(
            "not-an-instance: `{}` is not a preview instance",
            found.name
        )));
    }
    let workspace: WorkspaceId = found
        .workspace_id
        .parse()
        .map_err(|_| OneError::internal("a resource's workspace id"))?;
    if found.deleted_at.is_none() {
        store::tombstone_resource(
            &mut tx,
            &found.id,
            0,
            Some(&json!({ "disposable": true, "at": rfc3339(OffsetDateTime::now_utc()) })),
        )
        .await?;
        let row = resource(&mut tx, workspace, &found.id, true).await?;
        publish(&mut tx, workspace, "resource.deleted", resource_event(&row)).await?;
        audit(
            &mut tx,
            &Principal::System,
            workspace,
            "resource.deleted",
            &row.id,
            json!({ "name": row.name, "kind": row.kind, "ref_key": row.ref_key,
                    "preview_of": row.preview_of, "instance": true }),
        )
        .await?;
        purge_row(&mut tx, workspace, &row).await?;
    } else {
        purge_row(&mut tx, workspace, &found).await?;
    }
    tx.commit().await.map_err(store::pg)
}

// ── resources managed elsewhere (spec 080 / H59) ────────────────────────

/// The longest base of an owned resource's name: room for `-NN` within the 41 a name may hold.
const OWNED_BASE: usize = 36;

/// A valid resource name made of any words (`[a-z][a-z0-9-]{0,40}`): lower case, every run of
/// other characters a dash, a leading letter added when it starts with a digit, `resource` for
/// words with no letter or digit at all.
pub(crate) fn owned_name(words: &str) -> String {
    let mut out = String::new();
    for c in words.trim().chars().flat_map(char::to_lowercase) {
        if c.is_ascii_lowercase() || c.is_ascii_digit() {
            out.push(c);
        } else if !out.is_empty() && !out.ends_with('-') {
            out.push('-');
        }
    }
    let mut out = out.trim_end_matches('-').to_owned();
    if out.is_empty() {
        "resource".clone_into(&mut out);
    } else if out.starts_with(|c: char| c.is_ascii_digit()) {
        out.insert_str(0, "r-");
    }
    out.truncate(OWNED_BASE);
    out.trim_end_matches('-').to_owned()
}

/// Who may act on resources of `kind`, a kind managed elsewhere:
/// only the plugin that registered it ([`KindRegistration::owner`]), and only for a member of the
/// workspace. The platform itself ([`Principal::System`], the owner's clean-up) passes where
/// `system_may` says; it never creates.
///
/// [`KindRegistration::owner`]: ever_one_resources_api::kinds::KindRegistration::owner
async fn owned_caller(
    deps: &Deps,
    by: &ever_one_resources_api::slots::OwnedBy,
    kind: &str,
    system_may: bool,
) -> Result<(), OneError> {
    match deps.kinds.owner_of(kind) {
        Some(owner) if owner == by.plugin => {}
        Some(owner) => {
            return Err(OneError::forbidden(format!(
                "not-the-owner: resources of kind `{kind}` are the `{owner}` plugin's, not `{}`'s",
                by.plugin
            )));
        }
        None => {
            return Err(OneError::invalid(format!(
                "not-managed-elsewhere: `{kind}` is not a kind managed elsewhere"
            )));
        }
    }
    if system_may && matches!(by.principal, Principal::System) {
        return Ok(());
    }
    if deps
        .tenancy
        .effective_permissions(&by.principal, by.workspace)
        .await?
        .is_none()
    {
        return Err(OneError::forbidden(
            "not-a-member: who asks is not a member of this workspace",
        ));
    }
    Ok(())
}

/// Creates a resource of a kind managed elsewhere for the plugin that registered the kind: its
/// spec checked, no placement (it runs where it is), in the named environment of the
/// workspace's project, under the first free name of `name`, `name-2`, … .
pub(crate) async fn create_owned(
    deps: &Deps,
    request: ever_one_resources_api::slots::OwnedResource,
) -> Result<ever_one_resources_api::slots::OwnedCreated, OneError> {
    may_create_owned(deps, &request.by, &request.kind).await?;
    create_owned_checked(deps, request).await
}

/// Whether `by` may create resources of `kind` ([`create_owned`]'s checks of who asks), asked once
/// for many by an `OwnedMaker`.
pub(crate) async fn may_create_owned(
    deps: &Deps,
    by: &ever_one_resources_api::slots::OwnedBy,
    kind: &str,
) -> Result<(), OneError> {
    owned_caller(deps, by, kind, false).await
}

/// [`create_owned`] once [`may_create_owned`] passed for `request.by` and `request.kind` (the
/// slot's `OwnedMaker` holds to both).
pub(crate) async fn create_owned_checked(
    deps: &Deps,
    request: ever_one_resources_api::slots::OwnedResource,
) -> Result<ever_one_resources_api::slots::OwnedCreated, OneError> {
    let actor = Actor {
        account: request.by.principal.account(),
        principal: request.by.principal.clone(),
        workspace: request.by.workspace,
    };
    let project = deps.projects.by_id(&request.project_id).await?;
    if project.workspace != actor.workspace {
        return Err(OneError::not_found("project"));
    }
    let env = {
        let mut conn = deps.pool.acquire().await.map_err(store::pg)?;
        store::ensure_builtins(&mut conn, std::slice::from_ref(&project)).await?;
        store::environment_by_name(
            &mut conn,
            actor.workspace,
            &project.id,
            &request.environment,
        )
        .await?
        .ok_or_else(|| OneError::not_found("environment"))?
    };
    check_spec(deps, &actor, &request.kind, &request.spec, None).await?;
    labels::check(&request.labels).map_err(OneError::invalid)?;
    let base = owned_name(&request.name);
    let (actor, project, env_ref) = (&actor, &project, &env);
    let (kind, spec, labels) = (&request.kind, &request.spec, &request.labels);
    let stem = owned_stem(&base, OWNED_STEM_MIN);
    let made = take_owned_name(
        &base,
        move || {
            Box::pin(async move {
                let taken: std::collections::BTreeSet<String> = sqlx::query_scalar(
                    "SELECT name FROM p_resources.resources
                      WHERE environment_id = $1 AND deleted_at IS NULL AND ref_key = ''
                        AND starts_with(name, $2)",
                )
                .bind(&env_ref.id)
                .bind(stem)
                .fetch_all(&deps.pool)
                .await
                .map_err(store::pg)?
                .into_iter()
                .collect();
                Ok(taken)
            })
        },
        move |name: String| {
            Box::pin(async move {
                insert_row(
                    deps,
                    actor,
                    project,
                    env_ref,
                    kind,
                    &name,
                    spec,
                    None,
                    labels,
                    Some(false),
                    "resource.created",
                    json!({ "owned": true }),
                    None,
                    // A resource a plugin makes for itself carries no request key.
                    None,
                    None,
                )
                .await
            })
        },
        random_suffix,
    )
    .await?;
    match made {
        Some(row) => Ok(ever_one_resources_api::slots::OwnedCreated {
            id: row.id,
            name: row.name,
            project_id: row.project_id,
            environment_id: row.environment_id,
            environment: env.name,
        }),
        None => Err(OneError::Conflict(format!(
            "name-taken: in `{}`, every name of `{base}` tried was taken by another request \
             while this one was made; try again",
            env.name
        ))),
    }
}

/// One step of [`take_owned_name`]: reading the names taken, or inserting under one name.
type NameStep<'a, T> =
    std::pin::Pin<Box<dyn std::future::Future<Output = Result<T, OneError>> + Send + 'a>>;

/// Takes a name for a resource of a kind managed elsewhere (no fixed number of tries): the live
/// names that could clash are read (`taken`) and the first free one is inserted; a name another
/// request took meanwhile (`insert` answers `name-taken`) is looked for again, [`OWNED_NAME_RACES`]
/// times. After that the base cut short with a random suffix is tried, [`OWNED_RANDOM_TRIES`]
/// times: no other request races for such a name, so one lost race does not fail the request (nor
/// remove a whole adoption). `None` when every name tried was taken.
async fn take_owned_name<'a, T>(
    base: &str,
    taken: impl Fn() -> NameStep<'a, std::collections::BTreeSet<String>>,
    insert: impl Fn(String) -> NameStep<'a, T>,
    random: impl Fn() -> String,
) -> Result<Option<T>, OneError> {
    for attempt in 0..OWNED_NAME_RACES + OWNED_RANDOM_TRIES {
        let name = if attempt < OWNED_NAME_RACES {
            first_free_name(base, &taken().await?)
        } else {
            random_name(base, &random())
        };
        match insert(name).await {
            Ok(done) => return Ok(Some(done)),
            Err(OneError::Conflict(why)) if why.starts_with("name-taken") => {}
            Err(e) => return Err(e),
        }
    }
    Ok(None)
}

/// How many names with a random suffix [`take_owned_name`] tries once it lost
/// [`OWNED_NAME_RACES`] races for a numbered one.
const OWNED_RANDOM_TRIES: usize = 3;

/// `base` cut short with `-` and `suffix`, within the 41 characters a name may have.
fn random_name(base: &str, suffix: &str) -> String {
    let suffix = format!("-{suffix}");
    format!(
        "{}{suffix}",
        owned_stem(base, 41_usize.saturating_sub(suffix.len()))
    )
}

/// Eight lower-case characters of a fresh id's random part (Crockford base 32: digits and
/// letters only).
fn random_suffix() -> String {
    let id = ever_one_resources_api::ids::new_id(ever_one_resources_api::ids::RESOURCE);
    id.get(id.len().saturating_sub(8)..)
        .unwrap_or_default()
        .to_ascii_lowercase()
}

/// How many times [`take_owned_name`] looks for a free numbered name again when another request
/// took the one it found.
const OWNED_NAME_RACES: usize = 5;

/// The fewest characters of an owned name's base its suffixed names keep (a name holds at most
/// 41 characters, and `-NNNNNNNNNN` takes 11).
const OWNED_STEM_MIN: usize = 30;

/// The first `chars` characters of `base` (all ASCII), without a trailing dash.
fn owned_stem(base: &str, chars: usize) -> &str {
    base.get(..chars.min(base.len()))
        .unwrap_or(base)
        .trim_end_matches('-')
}

/// The first of `base`, `base-2`, `base-3`, … that `taken` does not hold, each cut to the 41
/// characters a name may have. One is always free within `taken.len() + 1` tries: each try is a
/// different name.
fn first_free_name(base: &str, taken: &std::collections::BTreeSet<String>) -> String {
    let mut n: usize = 1;
    loop {
        let name = if n == 1 {
            base.to_owned()
        } else {
            let suffix = format!("-{n}");
            format!(
                "{}{suffix}",
                owned_stem(base, 41_usize.saturating_sub(suffix.len()))
            )
        };
        if !taken.contains(&name) {
            return name;
        }
        n += 1;
    }
}

/// Removes a resource of a kind managed elsewhere for its owner: a tombstone (what it stood for
/// is not touched; only its owner could restore it). One that is gone already is not an error;
/// one of another kind than `kind` is refused, deleted or not.
pub(crate) async fn remove_owned(
    deps: &Deps,
    by: &ever_one_resources_api::slots::OwnedBy,
    kind: &str,
    id: &str,
) -> Result<(), OneError> {
    owned_caller(deps, by, kind, true).await?;
    let (workspace, principal) = (by.workspace, &by.principal);
    let mut tx = deps.pool.begin().await.map_err(store::pg)?;
    let current = match resource(&mut tx, workspace, id, true).await {
        Ok(current) => current,
        Err(OneError::NotFound(_)) => return Ok(()),
        Err(e) => return Err(e),
    };
    if current.kind != kind {
        return Err(OneError::invalid(format!(
            "kind-mismatch: `{}` is a resource of kind `{}`, not `{kind}`",
            current.name, current.kind
        )));
    }
    if current.deleted_at.is_some() {
        return Ok(());
    }
    // It holds no data, so the purge may take it after the grace period even if the kind's
    // plugin is off by then (an unknown kind is otherwise kept as if it held data).
    let confirmed = json!({
        "by": principal.account().map(|a| a.to_string()),
        "at": rfc3339(OffsetDateTime::now_utc()),
        "owned": true,
    });
    store::tombstone_resource(&mut tx, &current.id, GRACE_DAYS, Some(&confirmed)).await?;
    let row = resource(&mut tx, workspace, &current.id, false).await?;
    let mut data = resource_event(&row);
    if let Value::Object(map) = &mut data {
        map.insert("owned".into(), Value::Bool(true));
    }
    publish(&mut tx, workspace, "resource.deleted", data).await?;
    audit(
        &mut tx,
        principal,
        workspace,
        "resource.deleted",
        &row.id,
        json!({ "name": row.name, "kind": row.kind, "owned": true,
                "purge_after": row.purge_after.map(rfc3339) }),
    )
    .await?;
    tx.commit().await.map_err(store::pg)?;
    Ok(())
}

/// The owner's live resources of `query.kind` made before `query.older_than` ago, in id order
/// (its clean-up of those it no longer accounts for).
pub(crate) async fn list_owned(
    deps: &Deps,
    query: ever_one_resources_api::slots::OwnedQuery,
) -> Result<Vec<ever_one_resources_api::slots::OwnedListed>, OneError> {
    if deps.kinds.owner_of(&query.kind) != Some(query.plugin) {
        return Err(OneError::forbidden(format!(
            "not-the-owner: resources of kind `{}` are not the `{}` plugin's",
            query.kind, query.plugin
        )));
    }
    let older_than = f64::from(u32::try_from(query.older_than.as_secs()).unwrap_or(u32::MAX));
    let limit = i64::from(query.limit.clamp(1, 1000));
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT id, workspace_id FROM p_resources.resources
          WHERE kind = $1 AND deleted_at IS NULL
            AND created_at < now() - make_interval(secs => $2)
            AND ($3::text IS NULL OR workspace_id = $3)
            AND ($4::text IS NULL OR id > $4)
          ORDER BY id
          LIMIT $5",
    )
    .bind(&query.kind)
    .bind(older_than)
    .bind(query.workspace.map(|w| w.to_string()))
    .bind(query.after.as_deref())
    .bind(limit)
    .fetch_all(&deps.pool)
    .await
    .map_err(store::pg)?;
    rows.into_iter()
        .map(|(id, ws)| {
            let workspace = ws
                .parse::<WorkspaceId>()
                .map_err(|e| OneError::internal(format!("resource {id}'s workspace: {e}")))?;
            Ok(ever_one_resources_api::slots::OwnedListed::new(
                id, workspace,
            ))
        })
        .collect()
}

// ── manifest imports ────────────────────────────────────────────────────────

/// Creates a resource a manifest declares (its system labels included), in its environment, on
/// the environment's default placement checked as `create` checks it (the validator and every
/// `PlacementChecks` check: spec 035 / H14, a declared database's licence).
pub(crate) async fn create_declared(
    deps: &Deps,
    actor: &Actor,
    project: &ProjectRef,
    d: &ever_one_resources_api::manifests::DeclaredResource,
) -> Result<Resource, OneError> {
    not_managed_elsewhere(deps, &d.kind)?;
    let env = {
        let mut conn = deps.pool.acquire().await.map_err(store::pg)?;
        store::environment_by_name(&mut conn, actor.workspace, &project.id, &d.environment)
            .await?
            .ok_or_else(|| OneError::not_found("environment"))?
    };
    if !valid_resource_name(&d.name) {
        return Err(OneError::invalid(format!(
            "invalid-input: `{}` is not a resource name ([a-z][a-z0-9-]{{0,40}})",
            d.name
        )));
    }
    check_spec(deps, actor, &d.kind, &d.spec, None).await?;
    labels::check(&d.labels).map_err(OneError::invalid)?;
    let placement = check_placement(
        deps,
        actor,
        &Placed {
            project_id: &project.id,
            environment: &env.name,
            environment_id: &env.id,
            ref_key: "",
            environment_kind: EnvironmentKind::of_name(&env.name),
            kind: &d.kind,
            name: &d.name,
            spec: &d.spec,
        },
        env.default_placement.as_ref(),
        false,
    )
    .await?;
    insert_row(
        deps,
        actor,
        project,
        &env,
        &d.kind,
        &d.name,
        &d.spec,
        placement.as_ref(),
        &d.labels,
        None,
        "resource.created",
        json!({ "imported": true }),
        None,
        None,
        None,
    )
    .await
}

/// Brings an existing resource in line with what a manifest declares: its spec, and its system
/// labels (the person's own labels stay). A changed spec where the resource is placed is checked
/// against its target as `update_resource` checks it (spec 035 / H14).
pub(crate) async fn update_declared(
    deps: &Deps,
    actor: &Actor,
    id: &str,
    d: &ever_one_resources_api::manifests::DeclaredResource,
) -> Result<Resource, OneError> {
    let mut tx = deps.pool.begin().await.map_err(store::pg)?;
    let current = resource(&mut tx, actor.workspace, id, true).await?;
    live(&current)?;
    not_an_instance(&current)?;
    // Even when the manifest declares its very spec: an import would replace its system labels
    // (its `ever.runs-on` for the manifest's `ever.manifest`), and a later prune would then try
    // to delete it.
    not_managed_elsewhere(deps, &current.kind)?;
    check_spec(deps, actor, &current.kind, &d.spec, Some(&current.spec)).await?;
    let mut wanted: Labels = labels::from_json(&current.labels)
        .unwrap_or_default()
        .into_iter()
        .filter(|(k, _)| !labels::is_system(k))
        .collect();
    wanted.extend(d.labels.iter().map(|(k, v)| (k.clone(), v.clone())));
    labels::check(&wanted).map_err(OneError::invalid)?;
    let bump = d.spec != current.spec;
    if bump && current.placement.is_some() {
        check_placement(
            deps,
            actor,
            &Placed {
                project_id: &current.project_id,
                environment: &current.environment,
                environment_id: &current.environment_id,
                ref_key: &current.ref_key,
                environment_kind: EnvironmentKind::of_name(&current.environment),
                kind: &current.kind,
                name: &current.name,
                spec: &d.spec,
            },
            current.placement.as_ref(),
            true,
        )
        .await?;
    }
    store::update_resource(
        &mut tx,
        &current.id,
        &d.spec,
        current.placement.as_ref(),
        &wanted,
        current.prevent_destroy,
        bump,
    )
    .await?;
    let row = resource(&mut tx, actor.workspace, &current.id, false).await?;
    publish(
        &mut tx,
        actor.workspace,
        "resource.updated",
        resource_event(&row),
    )
    .await?;
    audit(
        &mut tx,
        &actor.principal,
        actor.workspace,
        "resource.updated",
        &row.id,
        json!({ "imported": true, "spec_changed": bump, "generation": row.generation }),
    )
    .await?;
    tx.commit().await.map_err(store::pg)?;
    Ok(row)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use ever_one_resources_api::model::valid_resource_name;

    use ever_one_core::OneError;

    use super::{
        OWNED_NAME_RACES, OWNED_RANDOM_TRIES, first_free_name, merge_patch, owned_name, owned_stem,
        random_name, random_suffix, take_owned_name,
    };

    /// Spec 033 / H12: an instance's overrides merge over its template's spec (RFC 7386).
    #[test]
    fn overrides_merge_over_the_template() {
        let mut spec = serde_json::json!({
            "image": "x",
            "source": { "kind": "git", "repo": "acme/shop", "ref": { "branch": "main" },
                        "auto": "push" }
        });
        merge_patch(
            &mut spec,
            &serde_json::json!({ "source": { "ref": { "branch": "feature/x", "tag": null },
                                             "auto": "off" } }),
        );
        assert_eq!(
            spec,
            serde_json::json!({
                "image": "x",
                "source": { "kind": "git", "repo": "acme/shop", "ref": { "branch": "feature/x" },
                            "auto": "off" }
            })
        );
        merge_patch(&mut spec, &serde_json::json!({ "image": null }));
        assert!(spec.get("image").is_none(), "null removes a key");
    }

    /// An owned resource's name has no fixed number of tries: the
    /// first free one of `base`, `base-2`, … is taken, however many are taken, and every one is a
    /// valid name that starts with the stem the clash lookup reads.
    #[test]
    fn an_owned_name_takes_the_first_free_suffix_with_no_fixed_limit() {
        let none = BTreeSet::new();
        assert_eq!(first_free_name("web", &none), "web", "control: free");
        let mut taken: BTreeSet<String> = BTreeSet::from(["web".to_owned()]);
        taken.extend((2..=50).map(|n| format!("web-{n}")));
        assert_eq!(first_free_name("web", &taken), "web-51");
        taken.extend((51..=1200).map(|n| format!("web-{n}")));
        assert_eq!(first_free_name("web", &taken), "web-1201");
        // A gap is filled first.
        taken.remove("web-7");
        assert_eq!(first_free_name("web", &taken), "web-7");
        // Words with no letter or digit all become `resource`, then `resource-2`, … .
        let resources: BTreeSet<String> = std::iter::once("resource".to_owned())
            .chain((2..=60).map(|n| format!("resource-{n}")))
            .collect();
        assert_eq!(
            first_free_name(&owned_name("★★"), &resources),
            "resource-61"
        );
        // The longest base is cut so that the suffix fits, and stays a valid name that starts with
        // the stem the clash lookup reads.
        let long = owned_name(&"a".repeat(60));
        assert_eq!(long.len(), 36);
        let mut taken: BTreeSet<String> = BTreeSet::from([long.clone()]);
        taken.extend((2..=9_999).map(|n| format!("{long}-{n}")));
        let name = first_free_name(&long, &taken);
        assert_eq!(name, format!("{}-10000", &long[..35]));
        assert!(valid_resource_name(&name), "{name}");
        assert!(name.starts_with(owned_stem(&long, super::OWNED_STEM_MIN)));
        // A stem never ends in a dash.
        assert_eq!(owned_stem("ab-cd", 3), "ab");
    }

    /// Runs a future whose every step is ready at once (the fakes below never wait).
    fn at_once<F: std::future::Future>(future: F) -> F::Output {
        let mut future = std::pin::pin!(future);
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        match future.as_mut().poll(&mut cx) {
            std::task::Poll::Ready(out) => out,
            std::task::Poll::Pending => panic!("a fake step waited"),
        }
    }

    /// The names [`take_owned_name`] tries for `web` when the first `lose` inserts lose their
    /// race to another request, and the name it took.
    fn tried_when_losing(lose: usize) -> (Vec<String>, Option<String>) {
        let tried = std::sync::Mutex::new(Vec::new());
        let made = at_once(take_owned_name::<String>(
            "web",
            || Box::pin(std::future::ready(Ok(BTreeSet::from(["api".to_owned()])))),
            |name: String| {
                let mut seen = tried
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                seen.push(name.clone());
                let taken_meanwhile = seen.len() <= lose;
                drop(seen);
                Box::pin(std::future::ready(if taken_meanwhile {
                    Err(OneError::Conflict(
                        "name-taken: another request took it".into(),
                    ))
                } else {
                    Ok(name)
                }))
            },
            random_suffix,
        ))
        .unwrap();
        let tried = tried
            .into_inner()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        (tried, made)
    }

    /// Once the races for a numbered name are lost, a name with
    /// a random suffix is tried, so the request (and the adoption it is part of) is not failed and
    /// undone for a name. Controls: a free name is taken at once; when every name tried is lost
    /// the answer says so; another error is never retried.
    #[test]
    fn an_owned_name_falls_back_to_a_random_suffix_after_lost_races() {
        // Control: free at once.
        assert_eq!(
            tried_when_losing(0),
            (vec!["web".to_owned()], Some("web".to_owned()))
        );
        // Every numbered try lost: the next is `web-` and eight random characters, and it is
        // taken.
        let (tried, made) = tried_when_losing(OWNED_NAME_RACES);
        assert_eq!(tried.len(), OWNED_NAME_RACES + 1, "{tried:?}");
        assert!(tried[..OWNED_NAME_RACES].iter().all(|n| n == "web"));
        let random = &tried[OWNED_NAME_RACES];
        assert_eq!(made.as_ref(), Some(random));
        assert!(random.starts_with("web-") && random.len() == 12, "{random}");
        assert!(valid_resource_name(random), "{random}");
        // Every name lost: none taken, and each random name was another.
        let (tried, made) = tried_when_losing(usize::MAX);
        assert_eq!(made, None);
        assert_eq!(tried.len(), OWNED_NAME_RACES + OWNED_RANDOM_TRIES);
        let randoms: BTreeSet<&String> = tried[OWNED_NAME_RACES..].iter().collect();
        assert_eq!(randoms.len(), OWNED_RANDOM_TRIES, "{tried:?}");
        // Another error is not retried.
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let failed = at_once(take_owned_name::<String>(
            "web",
            || Box::pin(std::future::ready(Ok(BTreeSet::new()))),
            |_| {
                calls.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                Box::pin(std::future::ready(Err(OneError::invalid("bad spec"))))
            },
            random_suffix,
        ));
        assert!(matches!(failed, Err(OneError::Invalid(_))));
        assert_eq!(calls.into_inner(), 1);
        // The longest base is cut so that the random suffix fits.
        let long = owned_name(&"a".repeat(60));
        let name = random_name(&long, &random_suffix());
        assert!(name.len() <= 41 && valid_resource_name(&name), "{name}");
    }

    /// Spec 080: any words a person gives an adopted thing make a valid resource name.
    #[test]
    fn an_owned_resource_gets_a_valid_name_from_any_words() {
        for (words, name) in [
            ("shop", "shop"),
            ("Shop Stack!", "shop-stack"),
            ("nginx.service", "nginx-service"),
            ("shop.example.com", "shop-example-com"),
            ("  --edge  proxy-- ", "edge-proxy"),
            ("9to5", "r-9to5"),
            ("*:443", "r-443"),
            ("Ünïcode café", "n-code-caf"),
            ("", "resource"),
            ("***", "resource"),
        ] {
            let made = owned_name(words);
            assert!(
                valid_resource_name(&made),
                "{words:?} made {made:?}, not a name"
            );
            assert_eq!(made, name, "{words:?}");
        }
        // Room is left for `-NN` within the 41 a name holds.
        let long = owned_name(&"a".repeat(300));
        assert!(long.len() <= 36 && valid_resource_name(&format!("{long}-50")));
        assert!(!owned_name(&format!("{}-x", "a".repeat(35))).ends_with('-'));
    }
}
