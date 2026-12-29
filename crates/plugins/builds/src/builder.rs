//! Starting, reading and cancelling builds: one path for `builds.start` and for the deployment
//! pipeline's build step, which reaches it through H10's
//! [`Builds`](ever_one_deploy_api::pipeline::Builds) slot.

use std::collections::BTreeMap;

use async_trait::async_trait;
use ever_one_core::{OneError, PendingEvent, Principal, WorkspaceId};
use ever_one_db::OutboxWriter;
use ever_one_deploy_api::pipeline::{BuildInput, BuildOrder, BuildState, Builder};
use ever_one_programs::{CANCEL, ProgramId, StartOptions};
use ever_one_resources_api::build::BuildSettings;
use serde_json::{Value, json};

use crate::Deps;
use crate::run::{Run, RunOptions, RunState};
use crate::store::{self, pg};

/// Builds a workspace may have waiting or running (decision 20: beyond, `429`).
pub const MAX_OPEN: i64 = 50;

/// What a start asks for.
#[derive(Debug, Clone)]
pub(crate) struct StartOrder {
    pub(crate) workspace: WorkspaceId,
    pub(crate) resource: String,
    /// A pinned source, or the resource's current source for a manual build.
    pub(crate) input: Option<BuildInput>,
    pub(crate) deployment: Option<String>,
    pub(crate) options: RunOptions,
    /// A start with a key seen before answers the same build.
    pub(crate) key: Option<String>,
    pub(crate) trigger: &'static str,
    pub(crate) principal: Option<Principal>,
}

struct Selected {
    commit: String,
    git_ref: Option<String>,
    upload: Option<crate::run::PinnedUpload>,
}

impl Selected {
    fn description(&self) -> Value {
        if let Some(upload) = &self.upload {
            json!({"kind":"upload", "upload_id":upload.source.upload_id,
                   "sha256":upload.source.sha256, "generation":upload.generation})
        } else {
            json!({"kind":"git", "commit":self.commit, "ref":self.git_ref})
        }
    }
}

async fn select_source(
    deps: &Deps,
    order: &StartOrder,
    resource: &ever_one_resources_api::slots::ResourceSnapshot,
) -> Result<Selected, OneError> {
    let source = &resource.spec["source"];
    if source["kind"] == "upload" {
        if let Some(pin) = &order.input {
            match pin {
                BuildInput::Upload { id, generation }
                    if *generation == resource.generation && source["upload_id"] == *id => {}
                _ => {
                    return Err(OneError::conflict(
                        "the selected source does not match the attached upload",
                    ));
                }
            }
        }
        let ever_one_vcs_api::BuildSource::Upload(archive) = deps
            .checkout
            .build_source(order.workspace, &resource.id, None)
            .await?
        else {
            return Err(OneError::conflict("the upload changed before build"));
        };
        if archive.resource_id != resource.id || source["upload_id"] != archive.upload_id {
            return Err(OneError::conflict(
                "the upload belongs to a different resource",
            ));
        }
        return Ok(Selected {
            commit: String::new(),
            git_ref: None,
            upload: Some(crate::run::PinnedUpload {
                generation: resource.generation,
                source: archive,
            }),
        });
    }
    let (commit, git_ref) = match &order.input {
        Some(BuildInput::Commit(sha)) => (sha.clone(), None),
        Some(BuildInput::Upload { .. }) => {
            return Err(OneError::conflict("the upload was detached"));
        }
        None => {
            let head = deps.heads.head(order.workspace, &resource.id).await?;
            (head.commit, Some(head.git_ref))
        }
    };
    Ok(Selected {
        commit,
        git_ref,
        upload: None,
    })
}

/// Starts a build (or finds the one its key started): `{id, program, replayed}`.
#[allow(
    clippy::too_many_lines,
    reason = "one transaction from the key lookup to the program start, read top to bottom"
)]
pub(crate) async fn start(deps: &Deps, order: StartOrder) -> Result<Value, OneError> {
    let starter = deps
        .starter
        .as_ref()
        .ok_or_else(|| OneError::NotConfigured("the programs engine is not running".into()))?;
    let resource = deps
        .specs
        .get(&order.resource)
        .await?
        .filter(|r| r.workspace == order.workspace && !r.deleted)
        .ok_or_else(|| OneError::not_found(format!("resource {}", order.resource)))?;
    // Spec 033 / H12 decision 11: whoever asks, an untrusted preview's build is untrusted (it
    // reads the cache, never writes it, and gets no secrets).
    let order = StartOrder {
        options: RunOptions {
            untrusted: order.options.untrusted || resource.untrusted,
            ..order.options
        },
        ..order
    };
    let settings = BuildSettings::of(&resource.spec).map_err(OneError::invalid)?;
    let selected = select_source(deps, &order, &resource).await?;
    let source = selected.description();
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    if let Some(key) = &order.key
        && let Some(id) = store::by_request_key(&mut tx, &resource.id, key).await?
    {
        return Ok(json!({ "id": id, "replayed": true }));
    }
    if store::open_count(&mut tx, order.workspace).await? >= MAX_OPEN {
        return Err(OneError::TooMany(format!(
            "this workspace has {MAX_OPEN} builds waiting or running; wait for some to end"
        )));
    }
    let id = ever_one_resources_api::ids::new_id("bld");
    let created_by = order
        .principal
        .as_ref()
        .and_then(Principal::account)
        .map(|a| a.to_string());
    let inserted = store::insert(
        &mut tx,
        &store::NewBuild {
            id: &id,
            workspace: order.workspace,
            project_id: &resource.project_id,
            environment_id: &resource.environment_id,
            resource_id: &resource.id,
            deployment_id: order.deployment.as_deref(),
            request_key: order.key.as_deref(),
            strategy: &settings.strategy,
            source: source.clone(),
            platforms: settings.platforms_for(&[]),
            trigger: order.trigger,
            created_by: created_by.clone(),
            trust: if order.options.untrusted {
                "untrusted"
            } else {
                "trusted"
            },
            force_rebuild: order.options.force,
            no_cache: order.options.no_cache,
            debug: order.options.debug,
            parent_id: None,
            processes: Vec::new(),
        },
    )
    .await?;
    if !inserted {
        // The same key, committed by a concurrent start between the lookup and the insert.
        drop(tx);
        let mut conn = deps.pool.acquire().await.map_err(pg)?;
        let key = order.key.as_deref().unwrap_or_default();
        let id = store::by_request_key(&mut conn, &resource.id, key)
            .await?
            .ok_or_else(|| OneError::Internal("a build's request key vanished".into()))?;
        return Ok(json!({ "id": id, "replayed": true }));
    }
    let mut state = RunState::new(
        &id,
        order.workspace,
        &resource.id,
        &selected.commit,
        order.options,
    );
    state.upload = selected.upload;
    let program = starter
        .start::<Run>(
            &mut tx,
            Some(&resource.id),
            &state,
            StartOptions {
                workspace: Some(order.workspace),
                created_by,
                on_conflict: None,
            },
        )
        .await?;
    store::set_program(&mut tx, &id, program.id.as_str()).await?;
    OutboxWriter::append(
        &mut tx,
        &PendingEvent::new(
            store::topic(order.workspace),
            "build.queued",
            json!({ "id": id, "resource_id": resource.id, "status": "queued",
                    "deployment_id": order.deployment }),
        ),
    )
    .await
    .map_err(OneError::from)?;
    if let Some(principal) = &order.principal {
        let entry = ever_one_audit::Entry::new(principal, "build.start")
            .target(id.clone())
            .data(
                json!({ "resource_id": resource.id, "commit": source["commit"], "source": source }),
            )
            .in_workspace(order.workspace);
        ever_one_audit::record(&mut tx, &entry)
            .await
            .map_err(OneError::from)?;
    }
    tx.commit().await.map_err(pg)?;
    Ok(json!({ "id": id, "program": program.id.to_string(), "replayed": false }))
}

/// Asks a build to stop (an ended build stays as it ended): `{id, status}`.
pub(crate) async fn cancel(
    deps: &Deps,
    workspace: Option<WorkspaceId>,
    id: &str,
) -> Result<Value, OneError> {
    let starter = deps
        .starter
        .as_ref()
        .ok_or_else(|| OneError::NotConfigured("the programs engine is not running".into()))?;
    let mut conn = deps.pool.acquire().await.map_err(pg)?;
    let row = store::row(&mut conn, id)
        .await?
        .filter(|r| workspace.is_none_or(|w| w == r.workspace))
        .ok_or_else(|| OneError::not_found(format!("build {id}")))?;
    if store::ENDED.contains(&row.status.as_str()) {
        return Ok(json!({ "id": id, "status": row.status }));
    }
    let program = row
        .program_id
        .as_deref()
        .ok_or_else(|| OneError::Internal(format!("build {id} has no program")))?;
    let program = ProgramId::parse(program)?;
    starter.signal(&mut conn, &program, CANCEL).await?;
    Ok(json!({ "id": id, "status": "canceling" }))
}

/// Where a build stands, as the deployment pipeline reads it.
fn state_of(row: &store::BuildRow) -> BuildState {
    match row.status.as_str() {
        "succeeded" => {
            let images: BTreeMap<String, String> = row
                .images
                .clone()
                .and_then(|v| serde_json::from_value(v).ok())
                .unwrap_or_default();
            BuildState::Built {
                images,
                reused: row.reused_from.is_some(),
            }
        }
        "skipped" => BuildState::Skipped,
        "failed" => BuildState::Failed(
            row.error
                .clone()
                .unwrap_or_else(|| "the build failed".to_owned()),
        ),
        "canceled" => BuildState::Failed("the build was canceled".to_owned()),
        _ => BuildState::Running,
    }
}

/// The builder behind H10's `Builds` slot.
pub(crate) struct PipelineBuilder(pub(crate) Deps);

#[async_trait]
impl Builder for PipelineBuilder {
    async fn start(&self, order: BuildOrder) -> Result<String, OneError> {
        let started = start(
            &self.0,
            StartOrder {
                workspace: order.workspace,
                resource: order.resource,
                input: Some(order.input),
                deployment: Some(order.deployment),
                options: RunOptions {
                    no_cache: order.no_cache,
                    force: order.force,
                    untrusted: false,
                    debug: false,
                },
                key: Some(order.key),
                trigger: "deploy",
                principal: None,
            },
        )
        .await?;
        started["id"]
            .as_str()
            .map(str::to_owned)
            .ok_or_else(|| OneError::Internal("a build started without an id".into()))
    }

    async fn state(&self, id: &str) -> Result<BuildState, OneError> {
        let mut conn = self.0.pool.acquire().await.map_err(pg)?;
        let row = store::row(&mut conn, id)
            .await?
            .ok_or_else(|| OneError::not_found(format!("build {id}")))?;
        Ok(state_of(&row))
    }

    async fn cancel(&self, id: &str) -> Result<(), OneError> {
        cancel(&self.0, None, id).await.map(|_| ())
    }

    async fn untrusted_refusal(&self, workspace: WorkspaceId) -> Result<Option<String>, OneError> {
        crate::run::refuses_untrusted(&self.0, workspace).await
    }
}

#[cfg(test)]
mod tests {
    use ever_one_deploy_api::pipeline::BuildState;
    use serde_json::{Value, json};

    use super::state_of;
    use crate::store::BuildRow;

    fn row(status: &str, images: Option<Value>, error: Option<&str>) -> BuildRow {
        BuildRow {
            workspace: ever_one_core::WorkspaceId::new(),
            status: status.into(),
            images,
            error: error.map(str::to_owned),
            reused_from: None,
            program_id: None,
        }
    }

    #[test]
    fn the_pipeline_reads_a_build_as_it_stands() {
        assert_eq!(state_of(&row("queued", None, None)), BuildState::Running);
        assert_eq!(state_of(&row("pushing", None, None)), BuildState::Running);
        let built = state_of(&row(
            "succeeded",
            Some(json!({ "": "reg.test/acme/web@sha256:00" })),
            None,
        ));
        let BuildState::Built { images, reused } = built else {
            panic!("built");
        };
        assert_eq!(images[""], "reg.test/acme/web@sha256:00");
        assert!(!reused);
        assert_eq!(
            state_of(&row("failed", None, Some("build-failed: exit 1"))),
            BuildState::Failed("build-failed: exit 1".into())
        );
        assert!(matches!(
            state_of(&row("canceled", None, None)),
            BuildState::Failed(_)
        ));
        assert_eq!(state_of(&row("skipped", None, None)), BuildState::Skipped);
    }
}
