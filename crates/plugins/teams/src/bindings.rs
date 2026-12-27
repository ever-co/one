//! Role bindings (spec 044 / H23 decisions 2, 12 and 27): `/v1/teams/{team}/bindings[/{id}]` and
//! the `access.bindings.*` actions, through the same functions.
//!
//! A binding names who (`{"account"}`, `{"service_account"}` or `{"group"}`), what (`{"preset"}`,
//! `{"level"}` or a custom `{"role"}`) and where (`{"workspace": true}`, `{"project"}`,
//! `{"environment"}`, `{"resource"}` or `{"target"}`). An environment's or resource's ancestors
//! come from the resource catalog, never from the request: they decide what the holder may see
//! around the object. Nobody grants what they do not hold there themselves: every token the
//! binding would give at its scope is checked against the person making it. Reading takes
//! `access:read`; changing `access:manage`. Each change is audited and announced as
//! `access.changed` on the team's topic.

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use ever_one_auth::service_accounts;
use ever_one_core::{AccessScope, AccountId, Authorizer as _, OneError};
use ever_one_http_api::{ApiError, ApiResult, CurrentPrincipal};
use ever_one_resources_api::slots::ScopeOf;
use ever_one_tenancy::bindings::{self, Binding, Grant, Listed, NewBinding, ScopeRef, Subject};
use ever_one_tenancy::conditions::Condition;
use ever_one_tenancy::custom_roles;
use ever_one_tenancy::levels::{Level, Preset};
use ever_one_tenancy::{Access, workspaces};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::PgConnection;
use time::OffsetDateTime;

use crate::{Deps, audit_entry, db, pg, publish, require};

/// `POST /bindings`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct NewBindingBody {
    pub(crate) subject: Value,
    pub(crate) grant: Value,
    pub(crate) scope: Value,
    #[serde(default)]
    pub(crate) condition: Option<Condition>,
    #[serde(default, with = "time::serde::rfc3339::option")]
    pub(crate) expires_at: Option<OffsetDateTime>,
}

/// `GET /bindings?subject=`.
#[derive(Debug, Default, Deserialize)]
pub(crate) struct ListQuery {
    /// An account, service account or group id.
    pub(crate) subject: Option<String>,
}

/// The one `key: "value"` of `object` among `keys`.
fn one_of<'a>(object: &'a Value, keys: &[&'static str]) -> Option<(&'static str, &'a str)> {
    let map = object.as_object()?;
    let mut found = keys
        .iter()
        .filter_map(|k| map.get(*k).and_then(Value::as_str).map(|v| (*k, v)));
    let first = found.next()?;
    (found.next().is_none() && map.len() == 1).then_some(first)
}

/// Who: a member of the team (a person or a service account), or one of its groups.
pub(crate) async fn subject_of(
    conn: &mut PgConnection,
    access: &Access,
    subject: &Value,
) -> ApiResult<Subject> {
    let Some((kind, id)) = one_of(subject, &["account", "service_account", "group"]) else {
        return Err(ApiError::invalid(
            "the subject is {\"account\": id}, {\"service_account\": name or id} or {\"group\": id}",
        ));
    };
    match kind {
        "account" => {
            let account: AccountId = id.parse().map_err(|_| ApiError::not_found("member"))?;
            workspaces::role_of(conn, access.workspace, account)
                .await
                .map_err(db)?
                .ok_or_else(|| ApiError::not_found("member"))?;
            Ok(Subject::Account(account.to_string()))
        }
        "service_account" => {
            let (account, _) = service_accounts::find(conn, access.workspace, id)
                .await
                .map_err(db)?
                .ok_or_else(|| ApiError::not_found("service account"))?;
            Ok(Subject::Account(account.to_string()))
        }
        _ => {
            let found: Option<String> =
                sqlx::query_scalar("SELECT id FROM one_groups WHERE workspace_id = $1 AND id = $2")
                    .bind(access.workspace.to_string())
                    .bind(id)
                    .fetch_optional(&mut *conn)
                    .await
                    .map_err(pg)?;
            found
                .map(Subject::Group)
                .ok_or_else(|| ApiError::not_found("group"))
        }
    }
}

/// What: a preset, a level, or one of the team's custom roles.
async fn grant_of(conn: &mut PgConnection, access: &Access, grant: &Value) -> ApiResult<Grant> {
    let Some((kind, name)) = one_of(grant, &["preset", "level", "role"]) else {
        return Err(ApiError::invalid(
            "the grant is {\"preset\": name}, {\"level\": name} or {\"role\": name}",
        ));
    };
    match kind {
        "preset" => Preset::parse(name)
            .map(Grant::Preset)
            .ok_or_else(|| ApiError::invalid(format!("no preset named `{name}`"))),
        "level" => Level::parse(name)
            .map(Grant::Level)
            .ok_or_else(|| ApiError::invalid(format!("no level named `{name}`"))),
        _ => {
            let tokens = custom_roles::permissions(conn, access.workspace, name)
                .await
                .map_err(db)?
                .ok_or_else(|| ApiError::invalid(format!("no custom role named `{name}`")))?;
            Ok(Grant::CustomRole {
                name: name.to_owned(),
                tokens: tokens.into_iter().collect(),
            })
        }
    }
}

/// Where, with the object's own scope (its ancestors and attributes, from the catalog).
pub(crate) async fn scope_of(
    deps: &Deps,
    access: &Access,
    scope: &Value,
) -> ApiResult<(ScopeRef, AccessScope)> {
    let map = scope.as_object();
    let id = |key: &str| map.and_then(|m| m.get(key)).and_then(Value::as_str);
    // The most specific key decides; ancestors a listing echoes are read from the catalog.
    if let Some(resource) = id("resource") {
        let found = deps
            .catalog
            .access_scope(access.workspace, ScopeOf::Resource(resource))
            .await?
            .ok_or_else(|| ApiError::not_found("resource"))?;
        let (Some(environment), Some(project)) = (found.environment.clone(), found.project.clone())
        else {
            return Err(ApiError::not_found("resource"));
        };
        return Ok((
            ScopeRef::Resource {
                id: resource.to_owned(),
                environment,
                project,
            },
            found,
        ));
    }
    if let Some(environment) = id("environment") {
        let found = deps
            .catalog
            .access_scope(access.workspace, ScopeOf::Environment(environment))
            .await?
            .ok_or_else(|| ApiError::not_found("environment"))?;
        let Some(project) = found.project.clone() else {
            return Err(ApiError::not_found("environment"));
        };
        return Ok((
            ScopeRef::Environment {
                id: environment.to_owned(),
                project,
            },
            found,
        ));
    }
    if let Some(project) = id("project") {
        let found = deps
            .catalog
            .access_scope(access.workspace, ScopeOf::Project(project))
            .await?
            .ok_or_else(|| ApiError::not_found("project"))?;
        return Ok((ScopeRef::Project(project.to_owned()), found));
    }
    if let Some(target) = id("target") {
        let scope = AccessScope {
            target: Some(target.to_owned()),
            ..AccessScope::default()
        };
        return Ok((ScopeRef::Target(target.to_owned()), scope));
    }
    if map.and_then(|m| m.get("workspace")) == Some(&Value::Bool(true)) {
        return Ok((ScopeRef::Workspace, AccessScope::default()));
    }
    Err(ApiError::invalid(
        "the scope is {\"workspace\": true}, {\"project\": id}, {\"environment\": id}, \
         {\"resource\": id} or {\"target\": id}",
    ))
}

/// Nobody grants what they do not hold: every token the binding would give at `scope` must be
/// one the person making it holds there.
async fn ensure_holds(
    deps: &Deps,
    access: &Access,
    grant: &Grant,
    scope: &AccessScope,
) -> ApiResult<()> {
    let catalog = deps.tenancy.catalog();
    for (token, level) in catalog.scoped() {
        if !grant.allows(token, level, scope) {
            continue;
        }
        match deps
            .tenancy
            .authorize_scoped(&access.principal, access.workspace, token, scope)
            .await
        {
            Ok(()) => {}
            Err(OneError::Forbidden(_) | OneError::NotFound(_)) => {
                return Err(ApiError::forbidden(format!(
                    "you cannot grant `{token}` there: you do not hold it"
                )));
            }
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}

/// [`ensure_holds`] for bindings that exist, each one's object read from the catalog. A binding
/// on an object that is gone grants nothing, so it asks nothing.
pub(crate) async fn ensure_holds_all(
    deps: &Deps,
    access: &Access,
    held: &[Binding],
) -> ApiResult<()> {
    for binding in held {
        let named = match &binding.scope {
            ScopeRef::Workspace => json!({ "workspace": true }),
            ScopeRef::Project(id) => json!({ "project": id }),
            ScopeRef::Environment { id, .. } => json!({ "environment": id }),
            ScopeRef::Resource { id, .. } => json!({ "resource": id }),
            ScopeRef::Target(id) => json!({ "target": id }),
        };
        let scope = match scope_of(deps, access, &named).await {
            Ok((_, scope)) => scope,
            Err(e) if e.status == 404 => continue,
            Err(e) => return Err(e),
        };
        ensure_holds(deps, access, &binding.grant, &scope).await?;
    }
    Ok(())
}

// ── operations (routes and actions) ─────────────────────────────────────────

/// The team's live bindings.
pub(crate) async fn list_in(
    deps: &Deps,
    access: &Access,
    subject: Option<&str>,
) -> ApiResult<Vec<Listed>> {
    let mut conn = deps.pool.acquire().await.map_err(pg)?;
    bindings::list(&mut conn, access.workspace, subject)
        .await
        .map_err(pg)
}

/// Creates a binding.
pub(crate) async fn create_in(
    deps: &Deps,
    access: &Access,
    body: NewBindingBody,
) -> ApiResult<Listed> {
    if body
        .expires_at
        .is_some_and(|at| at <= OffsetDateTime::now_utc())
    {
        return Err(ApiError::invalid("a binding expires in the future"));
    }
    let (scope_ref, scope) = scope_of(deps, access, &body.scope).await?;
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    let subject = subject_of(&mut tx, access, &body.subject).await?;
    let grant = grant_of(&mut tx, access, &body.grant).await?;
    ensure_holds(deps, access, &grant, &scope).await?;
    let id = bindings::create(
        &mut tx,
        access.workspace,
        &NewBinding {
            subject: subject.clone(),
            grant,
            scope: scope_ref,
            condition: body.condition,
            expires_at: body.expires_at,
            source: "manual",
            support_grant_id: None,
            created_by: access.account.to_string(),
        },
    )
    .await
    .map_err(|e| match e {
        sqlx::Error::Protocol(why) => ApiError::invalid(why),
        e => pg(e),
    })?;
    let subject_id = match &subject {
        Subject::Account(id) | Subject::Group(id) => id.clone(),
    };
    let listed = bindings::list(&mut tx, access.workspace, Some(&subject_id))
        .await
        .map_err(pg)?
        .into_iter()
        .find(|b| b.id == id)
        .ok_or_else(ApiError::internal)?;
    audit_entry(
        &mut tx,
        access,
        "access.binding_created",
        Some(format!("binding:{id}")),
        json!({ "subject": listed.subject, "grant": listed.grant, "scope": listed.scope,
                "conditional": listed.condition.is_some(), "expires_at": body.expires_at
                    .and_then(|at| at.format(&time::format_description::well_known::Rfc3339).ok()) }),
    )
    .await?;
    // A binding of one account re-checks that account's streams only.
    let account = match &subject {
        Subject::Account(account) => Some(account.clone()),
        Subject::Group(_) => None,
    };
    publish(
        &mut tx,
        access.workspace,
        "access.changed",
        json!({ "binding_id": id, "account_id": account, "change": "created" }),
    )
    .await?;
    tx.commit().await.map_err(pg)?;
    Ok(listed)
}

/// Removes a binding.
pub(crate) async fn delete_in(deps: &Deps, access: &Access, id: &str) -> ApiResult<()> {
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    let account: Option<String> = sqlx::query_scalar(
        "SELECT subject_id FROM one_role_bindings
          WHERE workspace_id = $1 AND id = $2 AND subject_kind = 'account'",
    )
    .bind(access.workspace.to_string())
    .bind(id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(pg)?;
    if !bindings::delete(&mut tx, access.workspace, id)
        .await
        .map_err(pg)?
    {
        return Err(ApiError::not_found("binding"));
    }
    audit_entry(
        &mut tx,
        access,
        "access.binding_deleted",
        Some(format!("binding:{id}")),
        json!({}),
    )
    .await?;
    publish(
        &mut tx,
        access.workspace,
        "access.changed",
        json!({ "binding_id": id, "account_id": account, "change": "deleted" }),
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
    Query(query): Query<ListQuery>,
) -> ApiResult<Json<Vec<Listed>>> {
    let access = require(&deps, &principal, &team, "access:read").await?;
    Ok(Json(
        list_in(&deps, &access, query.subject.as_deref()).await?,
    ))
}

pub(crate) async fn create(
    State(deps): State<Deps>,
    CurrentPrincipal(principal): CurrentPrincipal,
    Path(team): Path<String>,
    Json(body): Json<NewBindingBody>,
) -> ApiResult<(StatusCode, Json<Listed>)> {
    let access = require(&deps, &principal, &team, "access:manage").await?;
    Ok((
        StatusCode::CREATED,
        Json(create_in(&deps, &access, body).await?),
    ))
}

pub(crate) async fn remove(
    State(deps): State<Deps>,
    CurrentPrincipal(principal): CurrentPrincipal,
    Path((team, id)): Path<(String, String)>,
) -> ApiResult<StatusCode> {
    let access = require(&deps, &principal, &team, "access:manage").await?;
    delete_in(&deps, &access, &id).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::one_of;

    #[test]
    fn exactly_one_known_key() {
        let keys = ["account", "group"];
        assert_eq!(
            one_of(&json!({ "account": "acc_1" }), &keys),
            Some(("account", "acc_1"))
        );
        assert_eq!(
            one_of(&json!({ "account": "a", "group": "g" }), &keys),
            None
        );
        assert_eq!(one_of(&json!({ "account": 1 }), &keys), None);
        assert_eq!(one_of(&json!({ "user": "u" }), &keys), None);
        assert_eq!(one_of(&json!({ "account": "a", "x": 1 }), &keys), None);
        assert_eq!(one_of(&json!("account"), &keys), None);
    }
}
