//! Support grants (spec 044 / H23 decision 25): `/v1/teams/{team}/support-grants[/{id}:approve|
//! :reject|:revoke]` and the `support.*` actions.
//!
//! Staff never impersonate anyone. Elevated staff with `admin:staff` ask a team (by its id) for
//! `viewer` or `operator` on some of its projects, for up to 72 hours, giving a reason; staff ask
//! from a browser session only, as for every staff tool. An owner of the team (a person, never an
//! assistant or a key) approves: the staff account then holds role bindings (`source: support`)
//! on those projects until the grant ends, and nothing else in the team. An owner rejects a
//! request or revokes a grant at any time; its bindings go at once. Reading grants takes
//! `access:read`. Each step is audited (`support.requested|approved|rejected|revoked`) and
//! announced on the team's topic.

use std::str::FromStr as _;
use std::sync::Arc;

use async_trait::async_trait;
use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use ever_one_core::{AccountId, OneError, Principal, WorkspaceId};
use ever_one_http_api::{ApiError, ApiResult, CurrentPrincipal};
use ever_one_plugin_api::actions::required_str;
use ever_one_plugin_api::{Action, ActionContext};
use ever_one_resources_api::slots::ScopeOf;
use ever_one_tenancy::bindings::{self as tenancy_bindings, Grant, NewBinding, ScopeRef, Subject};
use ever_one_tenancy::levels::Preset;
use ever_one_tenancy::support::{self, Grant as SupportGrant, Request};
use ever_one_tenancy::{Access, workspaces};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{Deps, audit_entry, db, pg, publish, require};

/// `POST /support-grants` (staff).
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct NewRequest {
    pub(crate) projects: Vec<String>,
    pub(crate) level: String,
    pub(crate) reason: String,
    #[serde(default)]
    pub(crate) hours: Option<i32>,
}

/// What the owner decides.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Op {
    Approve,
    Reject,
    Revoke,
}

impl Op {
    fn parse(op: &str) -> Option<Self> {
        match op {
            "approve" => Some(Self::Approve),
            "reject" => Some(Self::Reject),
            "revoke" => Some(Self::Revoke),
            _ => None,
        }
    }
}

fn preset_of(level: &str) -> ApiResult<Preset> {
    match level {
        "viewer" => Ok(Preset::Viewer),
        "operator" => Ok(Preset::Operator),
        _ => Err(ApiError::invalid(
            "a support grant's level is `viewer` or `operator`",
        )),
    }
}

/// Only a person who owns the team decides on support access.
async fn owner(deps: &Deps, principal: &Principal, team: &str) -> ApiResult<Access> {
    if !matches!(
        principal,
        Principal::Account { .. } | Principal::WorkspaceSession { .. }
    ) {
        return Err(ApiError::forbidden(
            "an owner decides on support access from a signed-in session",
        ));
    }
    let access = require(deps, principal, team, "access:read").await?;
    let mut conn = deps.pool.acquire().await.map_err(pg)?;
    let role = workspaces::role_of(&mut conn, access.workspace, access.account)
        .await
        .map_err(db)?;
    if role.as_deref() != Some("owner") {
        return Err(ApiError::forbidden(
            "only an owner of the team decides on support access",
        ));
    }
    Ok(access)
}

/// A request's own fields, checked: its reason, trimmed, and its hours.
fn checked(body: &NewRequest) -> ApiResult<(&str, i32)> {
    preset_of(&body.level)?;
    let reason = body.reason.trim();
    if !(10..=500).contains(&reason.chars().count()) {
        return Err(ApiError::invalid(
            "say why support needs access, in 10 to 500 characters",
        ));
    }
    let hours = body.hours.unwrap_or(24);
    if !(1..=support::MAX_HOURS).contains(&hours) {
        return Err(ApiError::invalid(format!(
            "support access lasts 1 to {} hours",
            support::MAX_HOURS
        )));
    }
    if body.projects.is_empty() || body.projects.len() > support::MAX_PROJECTS {
        return Err(ApiError::invalid(format!(
            "name 1 to {} projects",
            support::MAX_PROJECTS
        )));
    }
    Ok((reason, hours))
}

/// Whether staff may ask this team: it exists, they are no member, and nothing of theirs waits
/// there.
async fn may_ask(deps: &Deps, workspace: WorkspaceId, account: AccountId) -> ApiResult<()> {
    let mut conn = deps.pool.acquire().await.map_err(pg)?;
    let live: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM one_workspaces WHERE id = $1 AND deleted_at IS NULL)",
    )
    .bind(workspace.to_string())
    .fetch_one(&mut *conn)
    .await
    .map_err(pg)?;
    if !live {
        return Err(ApiError::not_found("team"));
    }
    if workspaces::role_of(&mut conn, workspace, account)
        .await
        .map_err(db)?
        .is_some()
    {
        return Err(ApiError::conflict(
            "you are a member of this team: support access is for teams you are not in",
        ));
    }
    if support::waiting(&mut conn, workspace, account)
        .await
        .map_err(pg)?
    {
        return Err(ApiError::conflict(
            "you have a request waiting in this team already",
        ));
    }
    Ok(())
}

// ── operations ──────────────────────────────────────────────────────────────

/// Staff ask a team for access.
pub(crate) async fn request_in(
    deps: &Deps,
    principal: &Principal,
    team: &str,
    body: NewRequest,
) -> ApiResult<SupportGrant> {
    let Principal::Account { account, .. } = principal else {
        return Err(ApiError::not_found("not found"));
    };
    deps.staff.require(principal, "admin:staff").await?;
    let workspace = WorkspaceId::from_str(team).map_err(|_| ApiError::not_found("team"))?;
    let (reason, hours) = checked(&body)?;
    may_ask(deps, workspace, *account).await?;
    let mut projects = Vec::with_capacity(body.projects.len());
    for project in &body.projects {
        let found = deps
            .catalog
            .access_scope(workspace, ScopeOf::Project(project))
            .await?
            .and_then(|s| s.project)
            .ok_or_else(|| ApiError::not_found(format!("project `{project}`")))?;
        if !projects.contains(&found) {
            projects.push(found);
        }
    }
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    let id = support::request(
        &mut tx,
        workspace,
        &Request {
            staff: *account,
            projects: &projects,
            level: &body.level,
            reason,
            hours,
        },
    )
    .await
    .map_err(pg)?;
    let grant = support::get(&mut tx, workspace, &id, false)
        .await
        .map_err(pg)?
        .ok_or_else(ApiError::internal)?;
    let access = Access {
        principal: principal.clone(),
        account: *account,
        workspace,
        scope: None,
    };
    audit_entry(
        &mut tx,
        &access,
        "support.requested",
        Some(format!("support_grant:{id}")),
        json!({ "projects": projects, "level": body.level, "hours": hours, "reason": reason }),
    )
    .await?;
    publish(
        &mut tx,
        workspace,
        "support.requested",
        json!({ "grant_id": id, "status": "requested" }),
    )
    .await?;
    tx.commit().await.map_err(pg)?;
    Ok(grant)
}

/// The team's grants, newest first.
pub(crate) async fn list_in(deps: &Deps, access: &Access) -> ApiResult<Vec<SupportGrant>> {
    let mut conn = deps.pool.acquire().await.map_err(pg)?;
    support::list(&mut conn, access.workspace).await.map_err(pg)
}

/// An owner approves, rejects or revokes.
pub(crate) async fn decide_in(
    deps: &Deps,
    access: &Access,
    id: &str,
    op: Op,
) -> ApiResult<SupportGrant> {
    let by = access.account.to_string();
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    let grant = support::get(&mut tx, access.workspace, id, true)
        .await
        .map_err(pg)?
        .ok_or_else(|| ApiError::not_found("support grant"))?;
    let (wanted, action, change) = match op {
        Op::Approve => ("requested", "support.approved", "support_approved"),
        Op::Reject => ("requested", "support.rejected", "support_rejected"),
        Op::Revoke => ("approved", "support.revoked", "support_revoked"),
    };
    if grant.status != wanted {
        return Err(ApiError::conflict(format!(
            "the grant is {}: only a {wanted} one can be {}",
            grant.status,
            match op {
                Op::Approve => "approved",
                Op::Reject => "rejected",
                Op::Revoke => "revoked",
            }
        )));
    }
    match op {
        Op::Approve => {
            let preset = preset_of(&grant.level)?;
            let until = support::approve(&mut tx, access.workspace, id, &by)
                .await
                .map_err(pg)?;
            for project in &grant.projects {
                tenancy_bindings::create(
                    &mut tx,
                    access.workspace,
                    &NewBinding {
                        subject: Subject::Account(grant.staff_account_id.clone()),
                        grant: Grant::Preset(preset),
                        scope: ScopeRef::Project(project.clone()),
                        condition: None,
                        expires_at: Some(until),
                        source: "support",
                        support_grant_id: Some(id.to_owned()),
                        created_by: by.clone(),
                    },
                )
                .await
                .map_err(pg)?;
            }
        }
        Op::Reject => {
            support::end(&mut tx, access.workspace, id, "rejected", &by)
                .await
                .map_err(pg)?;
        }
        Op::Revoke => {
            support::end(&mut tx, access.workspace, id, "revoked", &by)
                .await
                .map_err(pg)?;
        }
    }
    audit_entry(
        &mut tx,
        access,
        action,
        Some(format!("support_grant:{id}")),
        json!({ "staff": grant.staff_account_id, "projects": grant.projects,
                "level": grant.level }),
    )
    .await?;
    publish(
        &mut tx,
        access.workspace,
        "access.changed",
        json!({ "account_id": grant.staff_account_id, "change": change }),
    )
    .await?;
    let now = support::get(&mut tx, access.workspace, id, false)
        .await
        .map_err(pg)?
        .ok_or_else(ApiError::internal)?;
    tx.commit().await.map_err(pg)?;
    Ok(now)
}

// ── routes ──────────────────────────────────────────────────────────────────

pub(crate) async fn request(
    State(deps): State<Deps>,
    CurrentPrincipal(principal): CurrentPrincipal,
    Path(team): Path<String>,
    Json(body): Json<NewRequest>,
) -> ApiResult<(StatusCode, Json<SupportGrant>)> {
    Ok((
        StatusCode::CREATED,
        Json(request_in(&deps, &principal, &team, body).await?),
    ))
}

pub(crate) async fn list(
    State(deps): State<Deps>,
    CurrentPrincipal(principal): CurrentPrincipal,
    Path(team): Path<String>,
) -> ApiResult<Json<Vec<SupportGrant>>> {
    let access = require(&deps, &principal, &team, "access:read").await?;
    Ok(Json(list_in(&deps, &access).await?))
}

/// `POST /support-grants/{id}:approve|:reject|:revoke`.
pub(crate) async fn op(
    State(deps): State<Deps>,
    CurrentPrincipal(principal): CurrentPrincipal,
    Path((team, id_op)): Path<(String, String)>,
) -> ApiResult<Json<SupportGrant>> {
    let Some((id, op)) = id_op
        .rsplit_once(':')
        .and_then(|(id, op)| Some((id, Op::parse(op)?)))
    else {
        return Err(ApiError::not_found("support grant"));
    };
    let access = owner(&deps, &principal, &team).await?;
    Ok(Json(decide_in(&deps, &access, id, op).await?))
}

// ── actions ─────────────────────────────────────────────────────────────────

/// `access.support.list|approve|reject|revoke`, for the team's owners (under the plugin's `access`
/// prefix, as the group actions are). Staff ask through the API from a browser session only, as for
/// every staff tool, so there is no `access.support.request`.
pub(crate) struct SupportAction(pub(crate) Deps, pub(crate) Option<Op>);

#[async_trait]
impl Action for SupportAction {
    fn name(&self) -> &'static str {
        match self.1 {
            None => "access.support.list",
            Some(Op::Approve) => "access.support.approve",
            Some(Op::Reject) => "access.support.reject",
            Some(Op::Revoke) => "access.support.revoke",
        }
    }
    fn description(&self) -> &'static str {
        match self.1 {
            None => "List the support access Ever staff asked for or hold in this team.",
            Some(Op::Approve) => {
                "Approve a support request (owners only): staff get its level on its projects until it ends."
            }
            Some(Op::Reject) => "Reject a support request (owners only).",
            Some(Op::Revoke) => {
                "End a support grant now (owners only); staff lose its access at once."
            }
        }
    }
    fn input_schema(&self) -> Value {
        match self.1 {
            None => json!({ "type": "object", "properties": {}, "additionalProperties": false }),
            Some(_) => json!({
                "type": "object",
                "properties": { "grant_id": { "type": "string", "description": "The grant's id (sg_…)." } },
                "required": ["grant_id"],
                "additionalProperties": false
            }),
        }
    }
    fn permission(&self) -> &'static str {
        "access:read"
    }
    fn destructive(&self) -> bool {
        matches!(self.1, Some(Op::Revoke | Op::Reject))
    }
    async fn run(&self, cx: &ActionContext, input: Value) -> Result<Value, OneError> {
        let one = crate::actions::api_to_one;
        let access = crate::actions::access(cx)?;
        let deps = &self.0;
        match self.1 {
            None => Ok(json!(list_in(deps, &access).await.map_err(one)?)),
            Some(op) => {
                let id = required_str(&input, "grant_id")?;
                let access = owner(deps, &cx.principal, &cx.workspace.to_string())
                    .await
                    .map_err(one)?;
                Ok(json!(decide_in(deps, &access, id, op).await.map_err(one)?))
            }
        }
    }
}

/// The `support.*` actions.
pub(crate) fn actions(deps: &Deps) -> Vec<Arc<dyn Action>> {
    [None, Some(Op::Approve), Some(Op::Reject), Some(Op::Revoke)]
        .into_iter()
        .map(|op| Arc::new(SupportAction(deps.clone(), op)) as Arc<dyn Action>)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::{Op, preset_of};

    #[test]
    fn ops_and_levels_are_named() {
        assert_eq!(Op::parse("approve"), Some(Op::Approve));
        assert_eq!(Op::parse("revoke"), Some(Op::Revoke));
        assert_eq!(Op::parse("override"), None);
        assert!(preset_of("viewer").is_ok() && preset_of("operator").is_ok());
        assert!(preset_of("admin").is_err());
    }
}
