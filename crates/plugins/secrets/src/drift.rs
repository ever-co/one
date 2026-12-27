//! Drift (spec 030 / H09 decision 22): "configuration changed — deploy to apply".
//!
//! The `secrets.drift` consumer (every `variables.changed`, a Zero secret's `secret.set` or
//! `secret.deleted`, and a resource's `resource.release_changed`) and the `secrets.drift_sweep`
//! schedule (every 5 minutes) recompute the configuration hash of each affected resource that
//! runs a release and compare it with the release's. A difference is recorded in
//! `p_secrets.drift` (the resource's `ConfigChanged` condition, with the names that differ) and
//! published once as `config.drifted`, with the resource's policy (decision 23); equality clears
//! it. Acting on the policy (`redeploy`, `restart`) is the deploy pipeline's (spec H10): this
//! module calls nothing, it says what changed.

use std::collections::{BTreeMap, BTreeSet};

use async_trait::async_trait;
use ever_one_core::{Event, OneError, PendingEvent, WorkspaceId};
use ever_one_db::OutboxWriter;
use ever_one_deploy_api::workload::{EnvVar, FileMount, Workload};
use ever_one_plugin_api::{EventConsumer, JobHandler, JobOutcome};
use ever_one_resources_api::slots::{CatalogScope, ResourceInfo};
use ever_one_secrets_api::config::{ResolveRequest, ResolvedConfig};
use serde_json::{Value, json};
use sqlx::Row;

use crate::Deps;
use crate::vars::{self, pg};

/// The sweep's job kind.
pub(crate) const SWEEP_JOB: &str = "secrets.drift_sweep";

/// What one check found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Check {
    /// The resource runs no release: nothing to compare with.
    NoRelease,
    /// The configuration is the release's.
    Same,
    /// It differs, in these names.
    Changed(Vec<String>),
    /// It does not resolve now (the next release would be refused): the problem.
    Unresolved(String),
}

/// The names whose delivered value differs between a release's first process and a resolution
/// (predefined values aside: they follow the release, not the configuration).
fn differing(release: &Workload, config: &ResolvedConfig) -> Vec<String> {
    let process = release.processes.first();
    let was: BTreeMap<&str, &EnvVar> = process
        .map(|p| p.env.iter().map(|v| (v.name.as_str(), v)).collect())
        .unwrap_or_default();
    let now: BTreeMap<String, EnvVar> = config
        .env
        .iter()
        .filter(|v| v.source.scope != "predefined")
        .map(|v| (v.name.clone(), v.to_env_var()))
        .collect();
    let mut names: BTreeSet<String> = BTreeSet::new();
    for (name, var) in &now {
        if was.get(name.as_str()).is_none_or(|old| *old != var) {
            names.insert(name.clone());
        }
    }
    for name in was.keys() {
        // What the release holds beyond the configuration is the spec's own `env` and the
        // predefined values; a configuration name that went away is in neither.
        if !now.contains_key(*name) && !name.starts_with("EVER_ONE_") && *name != "PORT" {
            names.insert((*name).to_owned());
        }
    }
    let was_files: BTreeMap<&str, &FileMount> = process
        .map(|p| p.files.iter().map(|f| (f.mount_path.as_str(), f)).collect())
        .unwrap_or_default();
    let now_files: BTreeMap<String, (String, FileMount)> = config
        .files
        .iter()
        .map(|f| (f.mount_path.clone(), (f.name.clone(), f.to_file_mount())))
        .collect();
    for (path, (name, file)) in &now_files {
        if was_files.get(path.as_str()).is_none_or(|old| *old != file) {
            names.insert(name.clone());
        }
    }
    for path in was_files.keys() {
        if !now_files.contains_key(*path) {
            names.insert((*path).to_owned());
        }
    }
    names.into_iter().collect()
}

/// Recomputes one resource's drift and records it.
pub(crate) async fn check(deps: &Deps, resource: &ResourceInfo) -> Result<Check, OneError> {
    let Some(release_id) = &resource.current_release_id else {
        clear(deps, &resource.id).await?;
        return Ok(Check::NoRelease);
    };
    let Some(release) = deps.catalog.release(resource.workspace, release_id).await? else {
        clear(deps, &resource.id).await?;
        return Ok(Check::NoRelease);
    };
    let config = match deps
        .config
        .resolve(&ResolveRequest::runtime(
            resource.workspace,
            resource.id.clone(),
        ))
        .await
    {
        Ok(config) => config,
        // The configuration does not resolve: the release that runs stays what it is, and the
        // next deploy says why. Not drift.
        Err(OneError::Invalid(why)) => return Ok(Check::Unresolved(why)),
        // Removed since the event: nothing to compare (an error here would hold the consumer on
        // this event for ever).
        Err(OneError::NotFound(_)) => {
            clear(deps, &resource.id).await?;
            return Ok(Check::NoRelease);
        }
        Err(e) => return Err(e),
    };
    if config.config_hash == release.config_hash {
        clear(deps, &resource.id).await?;
        return Ok(Check::Same);
    }
    let mut names = differing(&release.workload, &config);
    if names.is_empty() {
        // The hash moved without a visible name: the release was made without this resolver
        // (its hash is of nothing), or a spec `env` entry shadows a variable.
        names.push("(configuration)".to_owned());
    }
    record(
        deps,
        resource,
        &config.config_hash,
        &release.config_hash,
        &names,
    )
    .await?;
    Ok(Check::Changed(names))
}

async fn clear(deps: &Deps, resource_id: &str) -> Result<(), OneError> {
    sqlx::query("DELETE FROM p_secrets.drift WHERE resource_id = $1")
        .bind(resource_id)
        .execute(&deps.pool)
        .await
        .map_err(pg)?;
    Ok(())
}

/// Records the drift and publishes `config.drifted` when it is new or its names changed (a sweep
/// that finds the same drift again is silent).
async fn record(
    deps: &Deps,
    resource: &ResourceInfo,
    config_hash: &str,
    release_hash: &str,
    names: &[String],
) -> Result<(), OneError> {
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    let before = sqlx::query(
        "SELECT config_hash, names FROM p_secrets.drift WHERE resource_id = $1 FOR UPDATE",
    )
    .bind(&resource.id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(pg)?;
    if let Some(row) = &before {
        let hash: String = row.try_get("config_hash").map_err(pg)?;
        let old: Vec<String> = row.try_get("names").map_err(pg)?;
        if hash == config_hash && old == names {
            tx.rollback().await.map_err(pg)?;
            return Ok(());
        }
    }
    sqlx::query(
        "INSERT INTO p_secrets.drift
             (resource_id, workspace_id, config_hash, release_hash, names, since)
         VALUES ($1, $2, $3, $4, $5, now())
         ON CONFLICT (resource_id) DO UPDATE
            SET config_hash = EXCLUDED.config_hash, release_hash = EXCLUDED.release_hash,
                names = EXCLUDED.names",
    )
    .bind(&resource.id)
    .bind(resource.workspace.to_string())
    .bind(config_hash)
    .bind(release_hash)
    .bind(names)
    .execute(&mut *tx)
    .await
    .map_err(pg)?;
    let settings = vars::settings(&mut tx, &resource.id)
        .await?
        .unwrap_or_else(|| crate::ops::default_settings(resource));
    OutboxWriter::append(
        &mut tx,
        &PendingEvent::new(
            format!("secrets:{}", resource.workspace),
            "config.drifted",
            json!({ "resource_id": resource.id, "names": names,
                    "policy": settings.config_change }),
        ),
    )
    .await
    .map_err(OneError::from)?;
    tx.commit().await.map_err(pg)?;
    Ok(())
}

/// The resources an event may affect, those that run a release.
async fn affected(
    deps: &Deps,
    workspace: WorkspaceId,
    event: &Event,
) -> Result<Vec<ResourceInfo>, OneError> {
    let text = |key: &str| {
        event
            .data
            .get(key)
            .and_then(Value::as_str)
            .map(str::to_owned)
    };
    let one = if event.event_type == "resource.release_changed" {
        text("id")
    } else {
        text("resource_id")
    };
    if let Some(resource) = one {
        return Ok(deps
            .catalog
            .resource(workspace, &resource)
            .await?
            .into_iter()
            .collect());
    }
    let scope = if let Some(environment) = text("environment_id") {
        CatalogScope::Environment(environment)
    } else if let Some(project) = text("project_id") {
        CatalogScope::Project(project)
    } else if let Some(slug) = text("project") {
        // A Zero secret's event names its project by slug.
        match deps.projects.resolve(workspace, &slug).await {
            Ok(project) => CatalogScope::Project(project.id),
            Err(OneError::NotFound(_)) => return Ok(Vec::new()),
            Err(e) => return Err(e),
        }
    } else {
        CatalogScope::Workspace
    };
    Ok(deps
        .catalog
        .resources(workspace, scope)
        .await?
        .into_iter()
        .filter(|r| r.current_release_id.is_some())
        .collect())
}

/// The `secrets.drift` consumer.
pub(crate) struct DriftConsumer(pub(crate) Deps);

#[async_trait]
impl EventConsumer for DriftConsumer {
    fn name(&self) -> &'static str {
        "secrets.drift"
    }

    fn wants(&self, event_type: &str) -> bool {
        matches!(
            event_type,
            "variables.changed" | "secret.set" | "secret.deleted" | "resource.release_changed"
        )
    }

    async fn handle(&self, event: &Event) -> Result<(), OneError> {
        let Some(workspace) = event
            .topic
            .as_str()
            .split_once(':')
            .and_then(|(_, w)| w.parse::<WorkspaceId>().ok())
        else {
            return Ok(());
        };
        for resource in affected(&self.0, workspace, event).await? {
            check(&self.0, &resource).await?;
        }
        Ok(())
    }
}

/// The sweep: every resource that runs a release, in every workspace with variables or drift
/// (what an event cannot say: an output of another resource changed, a version moved).
pub(crate) struct Sweep(pub(crate) Deps);

#[async_trait]
impl JobHandler for Sweep {
    fn kind(&self) -> &'static str {
        SWEEP_JOB
    }

    async fn run(&self, _payload: Value) -> JobOutcome {
        match sweep(&self.0).await {
            Ok(_) => JobOutcome::Done,
            Err(e) => e.into(),
        }
    }
}

/// One sweep; how many resources it checked.
pub(crate) async fn sweep(deps: &Deps) -> Result<usize, OneError> {
    let workspaces: Vec<String> = sqlx::query_scalar(
        "SELECT workspace_id FROM p_secrets.variables WHERE deleted_at IS NULL
          UNION SELECT workspace_id FROM p_secrets.drift",
    )
    .fetch_all(&deps.pool)
    .await
    .map_err(pg)?;
    let mut checked = 0;
    for workspace in workspaces {
        let Ok(workspace) = workspace.parse::<WorkspaceId>() else {
            continue;
        };
        let mut running: Vec<String> = Vec::new();
        let listed = deps
            .catalog
            .resources(workspace, CatalogScope::Workspace)
            .await?;
        // The catalog lists at most 5,000: beyond that, what is missing may simply be unlisted.
        let complete = listed.len() < 5_000;
        for resource in listed {
            if resource.current_release_id.is_some() {
                check(deps, &resource).await?;
                running.push(resource.id);
                checked += 1;
            }
        }
        if !complete {
            continue;
        }
        // A resource that was removed, or runs nothing any more, has no condition to show.
        sqlx::query(
            "DELETE FROM p_secrets.drift WHERE workspace_id = $1 AND NOT (resource_id = ANY($2))",
        )
        .bind(workspace.to_string())
        .bind(&running)
        .execute(&deps.pool)
        .await
        .map_err(pg)?;
    }
    Ok(checked)
}

/// A resource's `ConfigChanged` condition, when its configuration differs from its release's.
pub(crate) async fn of(deps: &Deps, resource_id: &str) -> Result<Option<Value>, OneError> {
    sqlx::query("SELECT names, since FROM p_secrets.drift WHERE resource_id = $1")
        .bind(resource_id)
        .fetch_optional(&deps.pool)
        .await
        .map_err(pg)?
        .map(|row| {
            let names: Vec<String> = row.try_get("names").map_err(pg)?;
            let since: time::OffsetDateTime = row.try_get("since").map_err(pg)?;
            Ok(json!({
                "type": "ConfigChanged",
                "status": "true",
                "names": names,
                "message": "Configuration changed: deploy to apply.",
                "since": since
                    .format(&time::format_description::well_known::Rfc3339)
                    .unwrap_or_default(),
            }))
        })
        .transpose()
}
