//! Starting a preview's programs, for the actions and the triggers alike (spec 033 / H12): a
//! request makes or updates the group of a project's ref and starts `previews.reconcile`, or, for
//! an untrusted head that waits for a member (decision 10), records it as `pending_approval`; a
//! destroy starts `previews.destroy`. All are audited, as the person or as the platform.

use ever_one_core::{OneError, Principal, WorkspaceId};
use ever_one_db::PgConnection;
use ever_one_programs::StartOptions;
use serde_json::json;
use time::OffsetDateTime;

use crate::programs::{Destroy, DestroyState, Reconcile, ReconcileState};
use crate::{Deps, settings, store};

/// What a preview is asked to deploy.
#[derive(Debug, Clone)]
pub(crate) struct PreviewRequest<'a> {
    pub(crate) workspace: WorkspaceId,
    pub(crate) project_id: &'a str,
    /// `PreviewRef::key`.
    pub(crate) ref_key: &'a str,
    /// `manual`, `branch` or `pr`.
    pub(crate) origin: &'static str,
    pub(crate) commit: Option<&'a str>,
    pub(crate) image: Option<&'a str>,
    /// Who asks: a person, or the platform for a trigger.
    pub(crate) principal: &'a Principal,
    /// `trusted` or `untrusted` (decision 9).
    pub(crate) trust: &'static str,
    /// An untrusted head waits for a member's approval: recorded, nothing started.
    pub(crate) pending: bool,
    /// A pull request's number and head branch.
    pub(crate) number: Option<i32>,
    pub(crate) head_ref: Option<&'a str>,
    /// The branch a git instance follows: the branch itself, or a same-repository pull
    /// request's head.
    pub(crate) source_branch: Option<&'a str>,
    /// A pull request's repository: its host (`github`, …) and `owner/name`, for its feedback.
    pub(crate) host: Option<&'a str>,
    pub(crate) repo: Option<&'a str>,
}

/// What a reconcile needs that the group does not hold.
pub(crate) struct ReconcileRequest<'a> {
    pub(crate) workspace: WorkspaceId,
    pub(crate) preview: &'a str,
    pub(crate) project_id: &'a str,
    pub(crate) ref_key: &'a str,
    pub(crate) commit: Option<&'a str>,
    pub(crate) image: Option<&'a str>,
    pub(crate) source_branch: Option<&'a str>,
    pub(crate) expires_at: OffsetDateTime,
    pub(crate) principal: &'a Principal,
}

/// Starts `previews.reconcile` for a group in the caller's transaction; the program's id.
///
/// # Errors
/// `NotConfigured` without programs; storage failures.
pub(crate) async fn start_reconcile(
    deps: &Deps,
    tx: &mut PgConnection,
    r: &ReconcileRequest<'_>,
) -> Result<String, OneError> {
    let Some(engine) = &deps.starter else {
        return Err(OneError::NotConfigured(
            "this build runs no programs".into(),
        ));
    };
    let account = r.principal.account().map(|a| a.to_string());
    let started = engine
        .start::<Reconcile>(
            &mut *tx,
            Some(r.preview),
            &ReconcileState {
                workspace: r.workspace,
                preview: r.preview.to_owned(),
                project_id: r.project_id.to_owned(),
                ref_key: r.ref_key.to_owned(),
                request: ulid::Ulid::new().to_string().to_lowercase(),
                commit: r.commit.map(str::to_owned),
                image: r.image.map(str::to_owned),
                source_branch: r.source_branch.map(str::to_owned),
                expires_at: r.expires_at,
                actor: account.clone(),
                members: Vec::new(),
                failure: None,
                untrusted: false,
            },
            StartOptions {
                workspace: Some(r.workspace),
                created_by: account,
                on_conflict: None,
            },
        )
        .await?;
    let id = started.id.to_string();
    store::set_program(&mut *tx, r.preview, &id).await?;
    Ok(id)
}

/// Makes or updates the group of `request`'s ref and starts its reconcile, or records it as
/// waiting for an approval; the group's id.
///
/// # Errors
/// `NotConfigured` without programs; a group being made for the ref concurrently (conflict);
/// storage failures.
pub(crate) async fn start_preview(
    deps: &Deps,
    request: &PreviewRequest<'_>,
) -> Result<String, OneError> {
    let mut tx = deps.pool.begin().await.map_err(store::pg)?;
    let settings = settings::of_project(&mut tx, request.workspace, request.project_id).await?;
    let expires_at =
        OffsetDateTime::now_utc() + time::Duration::days(i64::from(settings.max_age_days));
    let status = if request.pending {
        "pending_approval"
    } else {
        "creating"
    };
    let live = store::live_of(&mut tx, request.project_id, request.ref_key).await?;
    let id = if let Some(id) = live {
        let updated = store::update_request(
            &mut tx,
            &id,
            request.commit,
            request.image,
            request.trust,
            status,
        )
        .await?;
        if !updated {
            return Err(OneError::Conflict(format!(
                "preview-destroying: `{}`'s preview is being destroyed; ask again once it is gone",
                request.ref_key
            )));
        }
        id
    } else {
        let id = format!("prv_{}", ulid::Ulid::new().to_string().to_lowercase());
        let made = store::insert(
            &mut tx,
            &store::NewPreview {
                id: &id,
                workspace: request.workspace,
                project_id: request.project_id,
                ref_key: request.ref_key,
                origin: request.origin,
                head_sha: request.commit,
                image: request.image,
                expires_at,
                trust: request.trust,
                status,
                number: request.number,
                head_ref: request.head_ref,
            },
        )
        .await?;
        if !made {
            return Err(OneError::Conflict(format!(
                "preview-exists: `{}` has a preview being made; try again",
                request.ref_key
            )));
        }
        id
    };
    crate::feedback::follow(deps, &mut tx, &id, request.host, request.repo).await?;
    if !request.pending {
        start_reconcile(
            deps,
            &mut tx,
            &ReconcileRequest {
                workspace: request.workspace,
                preview: &id,
                project_id: request.project_id,
                ref_key: request.ref_key,
                commit: request.commit,
                image: request.image,
                source_branch: request.source_branch,
                expires_at,
                principal: request.principal,
            },
        )
        .await?;
    }
    ever_one_audit::record(
        &mut tx,
        &ever_one_audit::Entry::new(
            request.principal,
            if request.pending {
                "preview.pending_approval"
            } else {
                "preview.created"
            },
        )
        .in_workspace(request.workspace)
        .target(format!("preview:{id}"))
        .data(
            json!({ "project_id": request.project_id, "ref_key": request.ref_key,
                      "origin": request.origin, "trust": request.trust,
                      "commit": request.commit, "image": request.image }),
        ),
    )
    .await
    .map_err(OneError::from)?;
    tx.commit().await.map_err(store::pg)?;
    Ok(id)
}

/// Decision 10: approves group `group`'s head commit `head`, only while it waits for an approval
/// at exactly that commit, and starts its reconcile at that commit (an untrusted head is not
/// followed as a branch); audited as `principal`, `via` the console or a comment. `false`
/// when the group no longer waits for that head.
///
/// # Errors
/// `NotConfigured` without programs; storage failures.
pub(crate) async fn approve_head(
    deps: &Deps,
    group: &store::Preview,
    head: &str,
    by: &str,
    principal: &Principal,
    via: &str,
) -> Result<bool, OneError> {
    let workspace: WorkspaceId = group
        .workspace_id
        .parse()
        .map_err(|_| OneError::internal("a preview row's workspace is not a workspace id"))?;
    let mut tx = deps.pool.begin().await.map_err(store::pg)?;
    if !store::approve(&mut tx, &group.id, head, by).await? {
        return Ok(false);
    }
    crate::feedback::arm(deps, &mut tx, &group.id).await?;
    start_reconcile(
        deps,
        &mut tx,
        &ReconcileRequest {
            workspace,
            preview: &group.id,
            project_id: &group.project_id,
            ref_key: &group.ref_key,
            commit: Some(head),
            image: None,
            source_branch: None,
            expires_at: group.expires_at,
            principal,
        },
    )
    .await?;
    ever_one_audit::record(
        &mut tx,
        &ever_one_audit::Entry::new(principal, "preview.approved")
            .in_workspace(workspace)
            .target(format!("preview:{}", group.id))
            .data(json!({ "ref_key": group.ref_key, "head_sha": head, "by": by, "via": via })),
    )
    .await
    .map_err(OneError::from)?;
    tx.commit().await.map_err(store::pg)?;
    Ok(true)
}

/// Starts destroying group `id`; the program's id.
///
/// # Errors
/// `NotConfigured` without programs; storage failures.
pub(crate) async fn start_destroy(
    deps: &Deps,
    workspace: WorkspaceId,
    id: &str,
    ref_key: &str,
    principal: &Principal,
) -> Result<String, OneError> {
    start_destroy_because(deps, workspace, id, ref_key, principal, None).await
}

/// [`start_destroy`], with why the platform destroys it (`expired`, `idle`) in the audit.
///
/// # Errors
/// `NotConfigured` without programs; storage failures.
pub(crate) async fn start_destroy_because(
    deps: &Deps,
    workspace: WorkspaceId,
    id: &str,
    ref_key: &str,
    principal: &Principal,
    why: Option<&str>,
) -> Result<String, OneError> {
    let Some(engine) = &deps.starter else {
        return Err(OneError::NotConfigured(
            "this build runs no programs".into(),
        ));
    };
    let mut tx = deps.pool.begin().await.map_err(store::pg)?;
    let started = engine
        .start::<Destroy>(
            &mut tx,
            Some(id),
            &DestroyState {
                workspace,
                preview: id.to_owned(),
                instances: Vec::new(),
                project_id: String::new(),
                sweep: false,
            },
            StartOptions {
                workspace: Some(workspace),
                created_by: principal.account().map(|a| a.to_string()),
                on_conflict: None,
            },
        )
        .await?;
    store::set_program(&mut tx, id, &started.id.to_string()).await?;
    ever_one_audit::record(
        &mut tx,
        &ever_one_audit::Entry::new(principal, "preview.destroyed")
            .in_workspace(workspace)
            .target(format!("preview:{id}"))
            .data(match why {
                Some(why) => json!({ "ref_key": ref_key, "why": why }),
                None => json!({ "ref_key": ref_key }),
            }),
    )
    .await
    .map_err(OneError::from)?;
    tx.commit().await.map_err(store::pg)?;
    Ok(started.id.to_string())
}

/// The nightly sweep's `previews.destroy`: tears down and removes `instances`, left behind
/// by destroyed group `id`, without touching the group; the program's id.
///
/// # Errors
/// `NotConfigured` without programs; storage failures.
pub(crate) async fn start_sweep(
    deps: &Deps,
    workspace: WorkspaceId,
    id: &str,
    instances: Vec<String>,
) -> Result<String, OneError> {
    let Some(engine) = &deps.starter else {
        return Err(OneError::NotConfigured(
            "this build runs no programs".into(),
        ));
    };
    let mut tx = deps.pool.begin().await.map_err(store::pg)?;
    let started = engine
        .start::<Destroy>(
            &mut tx,
            Some(id),
            &DestroyState {
                workspace,
                preview: id.to_owned(),
                instances: instances.into_iter().map(|i| (i, None)).collect(),
                project_id: String::new(),
                sweep: true,
            },
            StartOptions {
                workspace: Some(workspace),
                created_by: None,
                on_conflict: None,
            },
        )
        .await?;
    ever_one_audit::record(
        &mut tx,
        &ever_one_audit::Entry::new(&Principal::System, "preview.swept")
            .in_workspace(workspace)
            .target(format!("preview:{id}"))
            .data(json!({ "program": started.id.to_string() })),
    )
    .await
    .map_err(OneError::from)?;
    tx.commit().await.map_err(store::pg)?;
    Ok(started.id.to_string())
}
