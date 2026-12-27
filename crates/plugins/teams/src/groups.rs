//! Groups (spec 044 / H23 decisions 8 and 27): `/v1/teams/{team}/groups[/{group}[/members[/
//! {account}]]]` and the `access.groups.*` actions, through the same functions.
//!
//! A group is a team-level set of members that role bindings name (`{"group": id}`); it is flat
//! and a team has at most 200. A group is named in a path by its id or its name. Reading takes
//! `access:read`; changing `access:manage`. Putting someone in a group gives them what the
//! group's bindings grant, so whoever adds a member, or maps the group to an identity provider's
//! group (`sso_group`, whose members then join at each sign-in), must hold every token those
//! bindings give at their scopes, as when making the bindings. Each change is audited
//! (`access.group_*`) and announced as `access.changed` on the team's topic.

use std::sync::Arc;

use async_trait::async_trait;
use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use ever_one_core::OneError;
use ever_one_http_api::{ApiError, ApiResult, CurrentPrincipal};
use ever_one_plugin_api::actions::required_str;
use ever_one_plugin_api::{Action, ActionContext};
use ever_one_tenancy::Access;
use ever_one_tenancy::bindings::{self as tenancy_bindings, Subject};
use ever_one_tenancy::groups::{self, Changes, Group, Member};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Value, json};

use crate::{Deps, audit_entry, bindings, pg, publish, require};

/// The longest description.
const DESCRIPTION_MAX: usize = 500;

/// `Some(value)` for a present field, `null` included: with `#[serde(default)]`, an absent
/// field stays `None`, so `Option<Option<T>>` tells "leave it" from "clear it".
fn present<'de, D: Deserializer<'de>, T: Deserialize<'de>>(d: D) -> Result<Option<T>, D::Error> {
    T::deserialize(d).map(Some)
}

/// `POST /groups`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct NewGroup {
    pub(crate) name: String,
    #[serde(default)]
    pub(crate) description: Option<String>,
    #[serde(default)]
    pub(crate) sso_group: Option<String>,
}

/// `PATCH /groups/{group}`: absent leaves a field, `null` clears it.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
#[allow(
    clippy::option_option,
    reason = "absent leaves a field as it is, `null` clears it"
)]
pub(crate) struct GroupPatch {
    #[serde(default)]
    pub(crate) name: Option<String>,
    #[serde(default, deserialize_with = "present")]
    pub(crate) description: Option<Option<String>>,
    #[serde(default, deserialize_with = "present")]
    pub(crate) sso_group: Option<Option<String>>,
}

/// One group with its members.
#[derive(Debug, Serialize)]
pub(crate) struct Detail {
    #[serde(flatten)]
    group: Group,
    members: Vec<Member>,
}

fn check_name(name: &str) -> ApiResult<()> {
    if groups::valid_name(name) {
        Ok(())
    } else {
        Err(ApiError::invalid(
            "a group's name is a lowercase letter, then up to 40 lowercase letters, digits and dashes",
        ))
    }
}

fn check_description(description: Option<&str>) -> ApiResult<Option<String>> {
    let Some(text) = description.map(str::trim).filter(|d| !d.is_empty()) else {
        return Ok(None);
    };
    if text.chars().count() > DESCRIPTION_MAX {
        return Err(ApiError::invalid(format!(
            "a description is at most {DESCRIPTION_MAX} characters"
        )));
    }
    Ok(Some(text.to_owned()))
}

fn check_sso_group(sso_group: Option<&str>) -> ApiResult<Option<String>> {
    match sso_group.map(str::trim) {
        None | Some("") => Ok(None),
        Some(g) if groups::valid_sso_group(g) => Ok(Some(g.to_owned())),
        Some(_) => Err(ApiError::invalid(format!(
            "an identity provider's group name is 1 to {} characters",
            groups::SSO_GROUP_MAX
        ))),
    }
}

/// A taken name answers 409.
fn taken(e: sqlx::Error) -> ApiError {
    match &e {
        sqlx::Error::Database(d) if d.code().as_deref() == Some("23505") => {
            ApiError::conflict("the team has a group of that name")
        }
        _ => pg(e),
    }
}

/// The team's group named by `id_or_name`.
async fn find(deps: &Deps, access: &Access, id_or_name: &str) -> ApiResult<Group> {
    let mut conn = deps.pool.acquire().await.map_err(pg)?;
    groups::get(&mut conn, access.workspace, id_or_name)
        .await
        .map_err(pg)?
        .ok_or_else(|| ApiError::not_found("group"))
}

/// Whoever lets people into `group` holds what its bindings grant there (decision 8).
async fn ensure_holds_its_grants(deps: &Deps, access: &Access, group: &Group) -> ApiResult<()> {
    let held: Vec<_> = {
        let mut conn = deps.pool.acquire().await.map_err(pg)?;
        tenancy_bindings::of_workspace(&mut conn, access.workspace)
            .await
            .map_err(pg)?
    };
    let theirs: Vec<_> = held
        .into_iter()
        .filter(|b| b.subject == Subject::Group(group.id.clone()))
        .collect();
    bindings::ensure_holds_all(deps, access, &theirs).await
}

// ── operations (routes and actions) ─────────────────────────────────────────

/// The team's groups, by name.
pub(crate) async fn list_in(deps: &Deps, access: &Access) -> ApiResult<Vec<Group>> {
    let mut conn = deps.pool.acquire().await.map_err(pg)?;
    groups::list(&mut conn, access.workspace).await.map_err(pg)
}

/// One group with its members.
pub(crate) async fn show_in(deps: &Deps, access: &Access, id_or_name: &str) -> ApiResult<Detail> {
    let group = find(deps, access, id_or_name).await?;
    let mut conn = deps.pool.acquire().await.map_err(pg)?;
    let members = groups::members(&mut conn, &group.id).await.map_err(pg)?;
    Ok(Detail { group, members })
}

/// Creates a group.
pub(crate) async fn create_in(deps: &Deps, access: &Access, body: NewGroup) -> ApiResult<Group> {
    check_name(&body.name)?;
    let description = check_description(body.description.as_deref())?;
    let sso_group = check_sso_group(body.sso_group.as_deref())?;
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    let id = groups::create(
        &mut tx,
        access.workspace,
        &body.name,
        description.as_deref(),
        sso_group.as_deref(),
        &access.account.to_string(),
    )
    .await
    .map_err(taken)?
    .ok_or_else(|| {
        ApiError::conflict(format!(
            "a team has at most {} groups",
            groups::MAX_PER_WORKSPACE
        ))
    })?;
    let group = groups::get(&mut tx, access.workspace, &id)
        .await
        .map_err(pg)?
        .ok_or_else(ApiError::internal)?;
    audit_entry(
        &mut tx,
        access,
        "access.group_created",
        Some(format!("group:{id}")),
        json!({ "name": group.name, "sso_group": group.sso_group }),
    )
    .await?;
    publish(
        &mut tx,
        access.workspace,
        "access.changed",
        json!({ "group_id": id, "change": "group_created" }),
    )
    .await?;
    tx.commit().await.map_err(pg)?;
    Ok(group)
}

/// Changes a group's name, description or identity-provider group.
pub(crate) async fn update_in(
    deps: &Deps,
    access: &Access,
    id_or_name: &str,
    patch: GroupPatch,
) -> ApiResult<Group> {
    let group = find(deps, access, id_or_name).await?;
    if let Some(name) = &patch.name {
        check_name(name)?;
    }
    let changes = Changes {
        name: patch.name.clone(),
        description: patch
            .description
            .as_ref()
            .map(|d| check_description(d.as_deref()))
            .transpose()?,
        sso_group: patch
            .sso_group
            .as_ref()
            .map(|g| check_sso_group(g.as_deref()))
            .transpose()?,
    };
    // A newly mapped IdP group lets its members in at their next sign-in.
    if let Some(Some(mapped)) = &changes.sso_group
        && group.sso_group.as_ref() != Some(mapped)
    {
        ensure_holds_its_grants(deps, access, &group).await?;
    }
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    if !groups::update(&mut tx, access.workspace, &group.id, &changes)
        .await
        .map_err(taken)?
    {
        return Err(ApiError::not_found("group"));
    }
    let fields: Vec<&str> = [
        ("name", changes.name.is_some()),
        ("description", changes.description.is_some()),
        ("sso_group", changes.sso_group.is_some()),
    ]
    .into_iter()
    .filter_map(|(field, set)| set.then_some(field))
    .collect();
    let now = groups::get(&mut tx, access.workspace, &group.id)
        .await
        .map_err(pg)?
        .ok_or_else(ApiError::internal)?;
    audit_entry(
        &mut tx,
        access,
        "access.group_updated",
        Some(format!("group:{}", group.id)),
        json!({ "changed": fields, "name": now.name, "sso_group": now.sso_group }),
    )
    .await?;
    publish(
        &mut tx,
        access.workspace,
        "access.changed",
        json!({ "group_id": group.id, "change": "group_updated" }),
    )
    .await?;
    tx.commit().await.map_err(pg)?;
    Ok(now)
}

/// Deletes a group with its places and the role bindings that name it.
pub(crate) async fn delete_in(deps: &Deps, access: &Access, id_or_name: &str) -> ApiResult<()> {
    let group = find(deps, access, id_or_name).await?;
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    let bindings = groups::delete(&mut tx, access.workspace, &group.id)
        .await
        .map_err(pg)?
        .ok_or_else(|| ApiError::not_found("group"))?;
    audit_entry(
        &mut tx,
        access,
        "access.group_deleted",
        Some(format!("group:{}", group.id)),
        json!({ "name": group.name, "members": group.member_count, "bindings": bindings }),
    )
    .await?;
    publish(
        &mut tx,
        access.workspace,
        "access.changed",
        json!({ "group_id": group.id, "change": "group_deleted" }),
    )
    .await?;
    tx.commit().await.map_err(pg)?;
    Ok(())
}

/// Puts a member of the team (a person or a service account) in a group by hand.
pub(crate) async fn add_member_in(
    deps: &Deps,
    access: &Access,
    id_or_name: &str,
    who: &Value,
) -> ApiResult<Detail> {
    let group = find(deps, access, id_or_name).await?;
    let account = {
        let mut conn = deps.pool.acquire().await.map_err(pg)?;
        match bindings::subject_of(&mut conn, access, who).await? {
            Subject::Account(account) => account,
            Subject::Group(_) => {
                return Err(ApiError::invalid(
                    "groups are flat: a group holds members, never another group",
                ));
            }
        }
    };
    ensure_holds_its_grants(deps, access, &group).await?;
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    if groups::add(&mut tx, &group.id, &account, "manual")
        .await
        .map_err(pg)?
    {
        audit_entry(
            &mut tx,
            access,
            "access.group_member_added",
            Some(format!("group:{}", group.id)),
            json!({ "account": account, "source": "manual" }),
        )
        .await?;
        publish(
            &mut tx,
            access.workspace,
            "access.changed",
            json!({ "group_id": group.id, "account_id": account, "change": "member_added" }),
        )
        .await?;
    }
    tx.commit().await.map_err(pg)?;
    show_in(deps, access, &group.id).await
}

/// Takes an account out of a group: every place it has there, an `sso` one included (it comes
/// back at the person's next sign-in if the identity provider still says so).
pub(crate) async fn remove_member_in(
    deps: &Deps,
    access: &Access,
    id_or_name: &str,
    account: &str,
) -> ApiResult<()> {
    let group = find(deps, access, id_or_name).await?;
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    let sources = groups::remove(&mut tx, &group.id, account)
        .await
        .map_err(pg)?;
    if sources.is_empty() {
        return Err(ApiError::not_found("member of the group"));
    }
    audit_entry(
        &mut tx,
        access,
        "access.group_member_removed",
        Some(format!("group:{}", group.id)),
        json!({ "account": account, "sources": sources }),
    )
    .await?;
    publish(
        &mut tx,
        access.workspace,
        "access.changed",
        json!({ "group_id": group.id, "account_id": account, "change": "member_removed" }),
    )
    .await?;
    tx.commit().await.map_err(pg)?;
    Ok(())
}

// ── routes ──────────────────────────────────────────────────────────────────

pub(crate) async fn list(
    State(deps): State<Deps>,
    CurrentPrincipal(principal): CurrentPrincipal,
    Path(team): Path<String>,
) -> ApiResult<Json<Vec<Group>>> {
    let access = require(&deps, &principal, &team, "access:read").await?;
    Ok(Json(list_in(&deps, &access).await?))
}

pub(crate) async fn create(
    State(deps): State<Deps>,
    CurrentPrincipal(principal): CurrentPrincipal,
    Path(team): Path<String>,
    Json(body): Json<NewGroup>,
) -> ApiResult<(StatusCode, Json<Group>)> {
    let access = require(&deps, &principal, &team, "access:manage").await?;
    Ok((
        StatusCode::CREATED,
        Json(create_in(&deps, &access, body).await?),
    ))
}

pub(crate) async fn show(
    State(deps): State<Deps>,
    CurrentPrincipal(principal): CurrentPrincipal,
    Path((team, group)): Path<(String, String)>,
) -> ApiResult<Json<Detail>> {
    let access = require(&deps, &principal, &team, "access:read").await?;
    Ok(Json(show_in(&deps, &access, &group).await?))
}

pub(crate) async fn update(
    State(deps): State<Deps>,
    CurrentPrincipal(principal): CurrentPrincipal,
    Path((team, group)): Path<(String, String)>,
    Json(patch): Json<GroupPatch>,
) -> ApiResult<Json<Group>> {
    let access = require(&deps, &principal, &team, "access:manage").await?;
    Ok(Json(update_in(&deps, &access, &group, patch).await?))
}

pub(crate) async fn remove(
    State(deps): State<Deps>,
    CurrentPrincipal(principal): CurrentPrincipal,
    Path((team, group)): Path<(String, String)>,
) -> ApiResult<StatusCode> {
    let access = require(&deps, &principal, &team, "access:manage").await?;
    delete_in(&deps, &access, &group).await?;
    Ok(StatusCode::NO_CONTENT)
}

pub(crate) async fn members(
    State(deps): State<Deps>,
    CurrentPrincipal(principal): CurrentPrincipal,
    Path((team, group)): Path<(String, String)>,
) -> ApiResult<Json<Vec<Member>>> {
    let access = require(&deps, &principal, &team, "access:read").await?;
    Ok(Json(show_in(&deps, &access, &group).await?.members))
}

pub(crate) async fn add_member(
    State(deps): State<Deps>,
    CurrentPrincipal(principal): CurrentPrincipal,
    Path((team, group)): Path<(String, String)>,
    Json(who): Json<Value>,
) -> ApiResult<Json<Detail>> {
    let access = require(&deps, &principal, &team, "access:manage").await?;
    Ok(Json(add_member_in(&deps, &access, &group, &who).await?))
}

pub(crate) async fn remove_member(
    State(deps): State<Deps>,
    CurrentPrincipal(principal): CurrentPrincipal,
    Path((team, group, account)): Path<(String, String, String)>,
) -> ApiResult<StatusCode> {
    let access = require(&deps, &principal, &team, "access:manage").await?;
    remove_member_in(&deps, &access, &group, &account).await?;
    Ok(StatusCode::NO_CONTENT)
}

// ── actions ─────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GroupKind {
    List,
    Create,
    Update,
    Delete,
    AddMember,
    RemoveMember,
}

impl GroupKind {
    pub(crate) const ALL: [Self; 6] = [
        Self::List,
        Self::Create,
        Self::Update,
        Self::Delete,
        Self::AddMember,
        Self::RemoveMember,
    ];
}

/// `access.groups.*`.
pub(crate) struct GroupAction(pub(crate) Deps, pub(crate) GroupKind);

const GROUP_FIELD: &str = "group";

fn group_field() -> Value {
    json!({ "type": "string", "description": "The group's id or name." })
}

#[async_trait]
impl Action for GroupAction {
    fn name(&self) -> &'static str {
        match self.1 {
            GroupKind::List => "access.groups.list",
            GroupKind::Create => "access.groups.create",
            GroupKind::Update => "access.groups.update",
            GroupKind::Delete => "access.groups.delete",
            GroupKind::AddMember => "access.groups.add_member",
            GroupKind::RemoveMember => "access.groups.remove_member",
        }
    }
    fn description(&self) -> &'static str {
        match self.1 {
            GroupKind::List => {
                "List the team's groups, or one group's members when `group` is given."
            }
            GroupKind::Create => {
                "Create a group of team members that role bindings can name; `sso_group` maps an identity provider's group."
            }
            GroupKind::Update => {
                "Rename a group, or change its description or the identity provider's group it maps."
            }
            GroupKind::Delete => {
                "Delete a group: its members leave it and the role bindings that name it go."
            }
            GroupKind::AddMember => {
                "Put a team member or service account in a group; they get what the group's bindings grant."
            }
            GroupKind::RemoveMember => "Take an account out of a group.",
        }
    }
    fn input_schema(&self) -> Value {
        match self.1 {
            GroupKind::List => json!({
                "type": "object",
                "properties": { GROUP_FIELD: group_field() },
                "additionalProperties": false
            }),
            GroupKind::Create => json!({
                "type": "object",
                "properties": {
                    "name": { "type": "string", "pattern": "^[a-z][a-z0-9-]{0,40}$" },
                    "description": { "type": "string", "maxLength": DESCRIPTION_MAX },
                    "sso_group": { "type": "string", "maxLength": groups::SSO_GROUP_MAX }
                },
                "required": ["name"],
                "additionalProperties": false
            }),
            GroupKind::Update => json!({
                "type": "object",
                "properties": {
                    GROUP_FIELD: group_field(),
                    "name": { "type": "string", "pattern": "^[a-z][a-z0-9-]{0,40}$" },
                    "description": { "type": ["string", "null"], "maxLength": DESCRIPTION_MAX },
                    "sso_group": { "type": ["string", "null"], "maxLength": groups::SSO_GROUP_MAX }
                },
                "required": [GROUP_FIELD],
                "additionalProperties": false
            }),
            GroupKind::Delete => json!({
                "type": "object",
                "properties": { GROUP_FIELD: group_field() },
                "required": [GROUP_FIELD],
                "additionalProperties": false
            }),
            GroupKind::AddMember => json!({
                "type": "object",
                "properties": {
                    GROUP_FIELD: group_field(),
                    "account": { "type": "string", "description": "A team member's account id." },
                    "service_account": { "type": "string", "description": "A service account's name or id." }
                },
                "required": [GROUP_FIELD],
                "additionalProperties": false
            }),
            GroupKind::RemoveMember => json!({
                "type": "object",
                "properties": {
                    GROUP_FIELD: group_field(),
                    "account": { "type": "string", "description": "The account's id." }
                },
                "required": [GROUP_FIELD, "account"],
                "additionalProperties": false
            }),
        }
    }
    fn permission(&self) -> &'static str {
        match self.1 {
            GroupKind::List => "access:read",
            _ => "access:manage",
        }
    }
    fn destructive(&self) -> bool {
        matches!(self.1, GroupKind::Delete | GroupKind::RemoveMember)
    }
    async fn run(&self, cx: &ActionContext, input: Value) -> Result<Value, OneError> {
        let access = crate::actions::access(cx)?;
        let deps = &self.0;
        let one = crate::actions::api_to_one;
        let group = || required_str(&input, GROUP_FIELD);
        let answer = match self.1 {
            GroupKind::List => match input.get(GROUP_FIELD).and_then(Value::as_str) {
                Some(g) => json!(show_in(deps, &access, g).await.map_err(one)?),
                None => json!(list_in(deps, &access).await.map_err(one)?),
            },
            GroupKind::Create => {
                let body: NewGroup =
                    serde_json::from_value(input).map_err(|e| OneError::invalid(e.to_string()))?;
                json!(create_in(deps, &access, body).await.map_err(one)?)
            }
            GroupKind::Update => {
                let id = group()?.to_owned();
                let mut fields = input.clone();
                if let Some(map) = fields.as_object_mut() {
                    map.remove(GROUP_FIELD);
                }
                let patch: GroupPatch =
                    serde_json::from_value(fields).map_err(|e| OneError::invalid(e.to_string()))?;
                json!(update_in(deps, &access, &id, patch).await.map_err(one)?)
            }
            GroupKind::Delete => {
                delete_in(deps, &access, group()?).await.map_err(one)?;
                json!({ "deleted": group()? })
            }
            GroupKind::AddMember => {
                let who = match (
                    input.get("account").and_then(Value::as_str),
                    input.get("service_account").and_then(Value::as_str),
                ) {
                    (Some(account), None) => json!({ "account": account }),
                    (None, Some(name)) => json!({ "service_account": name }),
                    _ => {
                        return Err(OneError::invalid(
                            "give exactly one of `account` and `service_account`",
                        ));
                    }
                };
                json!(
                    add_member_in(deps, &access, group()?, &who)
                        .await
                        .map_err(one)?
                )
            }
            GroupKind::RemoveMember => {
                let account = required_str(&input, "account")?;
                remove_member_in(deps, &access, group()?, account)
                    .await
                    .map_err(one)?;
                json!({ "removed": account, "group": group()? })
            }
        };
        Ok(answer)
    }
}

/// The `access.groups.*` actions.
pub(crate) fn actions(deps: &Deps) -> Vec<Arc<dyn Action>> {
    GroupKind::ALL
        .into_iter()
        .map(|kind| Arc::new(GroupAction(deps.clone(), kind)) as Arc<dyn Action>)
        .collect()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::GroupPatch;

    #[test]
    fn a_patch_tells_absent_from_null() {
        let p: GroupPatch = serde_json::from_value(json!({ "sso_group": null })).unwrap();
        assert_eq!(p.sso_group, Some(None));
        assert_eq!(p.description, None);
        let p: GroupPatch =
            serde_json::from_value(json!({ "description": "Payments", "name": "pay" })).unwrap();
        assert_eq!(p.description, Some(Some("Payments".into())));
        assert_eq!(p.name.as_deref(), Some("pay"));
        assert!(serde_json::from_value::<GroupPatch>(json!({ "members": [] })).is_err());
    }
}
