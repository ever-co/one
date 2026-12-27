//! `access.check` (spec 044 / H23 decision 28): why an account may, or may not, use a permission
//! on an object. `POST /v1/teams/{team}/access/check` and the `access.check` action share
//! [`check_in`].
//!
//! Members ask about themselves; asking about anyone else takes `access:read`, and so does seeing
//! who holds a permission someone lacks (it names other people, as `access:read` does). The answer
//! explains the team role and the role bindings, the account's own and its groups'. What narrows
//! one request further (an API key's scopes and restriction, the team's sign-in rules) is not part
//! of it.

use std::collections::{BTreeMap, BTreeSet};

use axum::Json;
use axum::extract::{Path, State};
use ever_one_core::{AccessScope, AccountId, Authorizer as _};
use ever_one_http_api::{ApiError, ApiResult, CurrentPrincipal};
use ever_one_tenancy::bindings::{self, Binding, Decision, GrantedBy, Holder, ScopeRef, Subject};
use ever_one_tenancy::{Access, custom_roles, roles, workspaces};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sqlx::PgConnection;

use crate::bindings::{scope_of, subject_of};
use crate::{Deps, db, pg, require};

/// How many holders an answer names.
const HOLDERS_SHOWN: usize = 10;

/// `POST /access/check`, and the action's input.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CheckBody {
    /// `{"account": id}` or `{"service_account": name or id}`; the caller when absent.
    #[serde(default)]
    pub(crate) subject: Option<Value>,
    /// A permission token (`deployments:deploy`).
    pub(crate) permission: String,
    /// Where, as a binding's scope; the workspace when absent.
    #[serde(default)]
    pub(crate) scope: Option<Value>,
}

/// One holder of a permission.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct HolderView {
    /// The account's id.
    pub(crate) account: String,
    /// Its name.
    pub(crate) name: String,
    /// What gives it: "role `admin`", "binding `rb_…`" or "group `ops` (binding `rb_…`)".
    pub(crate) via: String,
}

/// The answer.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct Checked {
    /// Whom it is about.
    pub(crate) account: String,
    /// The permission asked about.
    pub(crate) permission: String,
    /// The object, in words.
    pub(crate) on: String,
    /// Whether the account holds the permission there.
    pub(crate) allowed: bool,
    /// The decision in one sentence.
    pub(crate) because: String,
    /// `{"role": name}` or `{"binding": {id, subject, grant, scope}}`; absent when refused.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) granted_by: Option<Value>,
    /// Who holds it there, at most ten (a refusal, for `access:read` holders only).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) holders: Option<Vec<HolderView>>,
    /// How many hold it there in all.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) holders_total: Option<usize>,
}

/// Answers `body` for the person behind `access`.
pub(crate) async fn check_in(deps: &Deps, access: &Access, body: CheckBody) -> ApiResult<Checked> {
    let catalog = deps.tenancy.catalog();
    let permission = body.permission.as_str();
    if !catalog.contains(permission) {
        return Err(ApiError::invalid(format!(
            "no permission named `{permission}`"
        )));
    }
    let may_read = deps
        .tenancy
        .authorize(&access.principal, access.workspace, "access:read")
        .await
        .is_ok();
    let mut conn = deps.pool.acquire().await.map_err(pg)?;
    let account = whom(&mut conn, access, body.subject.as_ref(), may_read).await?;
    let (_, scope) = match &body.scope {
        None => (ScopeRef::Workspace, AccessScope::default()),
        Some(scope) => scope_of(deps, access, scope).await?,
    };
    let id: AccountId = account.parse().map_err(|_| ApiError::not_found("member"))?;
    let role = workspaces::role_of(&mut conn, access.workspace, id)
        .await
        .map_err(db)?;
    let tokens = deps
        .tenancy
        .permissions_of(access.workspace, id)
        .await?
        .ok_or_else(|| ApiError::not_found("member"))?;
    let held = bindings::load(&mut conn, access.workspace, &account)
        .await
        .map_err(pg)?;
    let holder = Holder {
        role: &tokens,
        bindings: &held,
        key_scopes: &[],
    };
    let decision = bindings::decide(catalog, &holder, permission, &scope);
    // Decision 10: an object the person cannot see is not there, for them as for anyone without
    // `access:read`.
    if decision == Decision::NotFound && !may_read {
        return Err(ApiError::not_found(scope.describe()));
    }
    let on = scope.describe();
    let mut checked = Checked {
        account,
        permission: permission.to_owned(),
        on,
        allowed: false,
        because: String::new(),
        granted_by: None,
        holders: None,
        holders_total: None,
    };
    match bindings::granted_by(catalog, &tokens, &held, permission, &scope) {
        Some(GrantedBy::Role) => {
            let role = role.unwrap_or_default();
            checked.allowed = true;
            checked.because = format!("allowed by the team role `{role}`");
            checked.granted_by = Some(json!({ "role": role }));
        }
        Some(GrantedBy::Binding(binding)) => {
            let group = match &binding.subject {
                Subject::Group(group) => Some(group_name(&mut conn, group).await?),
                Subject::Account(_) => None,
            };
            checked.allowed = true;
            checked.because = allowed_by(binding, group.as_deref(), &scope);
            checked.granted_by = Some(json!({ "binding": binding_view(binding) }));
        }
        None if may_read => {
            let all = holders(deps, &mut conn, access, permission, &scope).await?;
            checked.because = missing(permission, &checked.on, &all);
            checked.holders_total = Some(all.len());
            checked.holders = Some(all.into_iter().take(HOLDERS_SHOWN).collect());
        }
        None => checked.because = missing(permission, &checked.on, &[]),
    }
    Ok(checked)
}

/// Whom the check is about: the caller, or the subject named. Asking about anyone else is refused
/// before the lookup, so the answer says nothing of who is a member.
async fn whom(
    conn: &mut PgConnection,
    access: &Access,
    subject: Option<&Value>,
    may_read: bool,
) -> ApiResult<String> {
    let own = access.account.to_string();
    let Some(subject) = subject else {
        return Ok(own);
    };
    if !may_read && subject.get("account").and_then(Value::as_str) != Some(own.as_str()) {
        return Err(ApiError::forbidden(
            "asking about someone else takes `access:read`",
        ));
    }
    match subject_of(conn, access, subject).await? {
        Subject::Account(id) => Ok(id),
        Subject::Group(_) => Err(ApiError::invalid(
            "ask about an account or a service account, not a group",
        )),
    }
}

/// "missing `deployments:deploy` on …", with the first holders named and how many more there are.
fn missing(permission: &str, on: &str, holders: &[HolderView]) -> String {
    let mut text = format!("missing `{permission}` on {on}");
    if holders.is_empty() {
        return text;
    }
    let named: Vec<String> = holders
        .iter()
        .take(HOLDERS_SHOWN)
        .map(|h| format!("{} ({})", h.name, h.via))
        .collect();
    text.push_str("; holders: ");
    text.push_str(&named.join(", "));
    if let Some(more) = holders.len().checked_sub(HOLDERS_SHOWN).filter(|n| *n > 0) {
        text.push_str(", and ");
        text.push_str(&more.to_string());
        text.push_str(" more");
    }
    text
}

/// "allowed by binding `rb_…` (developer on project `shop`)", naming the group it came through.
fn allowed_by(binding: &Binding, group: Option<&str>, checked: &AccessScope) -> String {
    let through = group
        .map(|g| format!(" of group `{g}`"))
        .unwrap_or_default();
    format!(
        "allowed by binding `{}`{through} ({} on {})",
        binding.id,
        binding.grant.stored().1,
        scope_words(&binding.scope, checked)
    )
}

/// A binding's scope in words, with the names the checked object carries where it is inside it.
fn scope_words(scope: &ScopeRef, checked: &AccessScope) -> String {
    let project = |id: &str| {
        if checked.project.as_deref() == Some(id) {
            checked
                .project_slug
                .clone()
                .unwrap_or_else(|| id.to_owned())
        } else {
            id.to_owned()
        }
    };
    match scope {
        ScopeRef::Workspace => "the workspace".to_owned(),
        ScopeRef::Project(id) => format!("project `{}`", project(id)),
        ScopeRef::Environment { id, project: of } => {
            let name = if checked.environment.as_deref() == Some(id.as_str()) {
                checked.env_name.clone().unwrap_or_else(|| id.clone())
            } else {
                id.clone()
            };
            format!("environment `{name}` of `{}`", project(of))
        }
        ScopeRef::Resource { id, .. } => format!("resource `{id}`"),
        ScopeRef::Target(id) => format!("target `{id}`"),
    }
}

/// A binding as `granted_by` shows it, in the listing's shape.
fn binding_view(binding: &Binding) -> Value {
    let one = |key: &str, value: &str| {
        let mut map = Map::new();
        map.insert(key.to_owned(), Value::String(value.to_owned()));
        Value::Object(map)
    };
    let subject = match &binding.subject {
        Subject::Account(id) => one("account", id),
        Subject::Group(id) => one("group", id),
    };
    let (kind, name) = binding.grant.stored();
    let grant = one(if kind == "custom_role" { "role" } else { kind }, name);
    let scope = match &binding.scope {
        ScopeRef::Workspace => json!({ "workspace": true }),
        ScopeRef::Project(id) => json!({ "project": id }),
        ScopeRef::Environment { id, project } => json!({ "environment": id, "project": project }),
        ScopeRef::Resource {
            id,
            environment,
            project,
        } => json!({ "resource": id, "environment": environment, "project": project }),
        ScopeRef::Target(id) => json!({ "target": id }),
    };
    json!({ "id": binding.id, "subject": subject, "grant": grant, "scope": scope })
}

async fn group_name(conn: &mut PgConnection, group: &str) -> ApiResult<String> {
    let name: Option<String> = sqlx::query_scalar("SELECT name FROM one_groups WHERE id = $1")
        .bind(group)
        .fetch_optional(&mut *conn)
        .await
        .map_err(pg)?;
    Ok(name.unwrap_or_else(|| group.to_owned()))
}

/// Everyone who holds `permission` on the object at `scope`: by their team role, then by a
/// binding of theirs or of a group they are in; each once, the first way found.
async fn holders(
    deps: &Deps,
    conn: &mut PgConnection,
    access: &Access,
    permission: &str,
    scope: &AccessScope,
) -> ApiResult<Vec<HolderView>> {
    let catalog = deps.tenancy.catalog();
    let mut found: Vec<HolderView> = Vec::new();
    let mut seen: BTreeSet<String> = BTreeSet::new();
    let mut custom: BTreeMap<String, bool> = BTreeMap::new();
    let mut shown: BTreeMap<String, String> = BTreeMap::new();
    for member in workspaces::members(conn, access.workspace)
        .await
        .map_err(db)?
    {
        let grants = if roles::is_base(&member.role) {
            catalog.grants_of(&member.role).contains(permission)
        } else if let Some(known) = custom.get(&member.role) {
            *known
        } else {
            let tokens = custom_roles::permissions(conn, access.workspace, &member.role)
                .await
                .map_err(db)?
                .unwrap_or_default();
            let grants = tokens.iter().any(|t| t == permission);
            custom.insert(member.role.clone(), grants);
            grants
        };
        let account = member.account_id.to_string();
        // An account that signed in by email link has no name until it sets one.
        let name = if member.name.is_empty() {
            member.email
        } else {
            member.name
        };
        shown.insert(account.clone(), name.clone());
        if grants && seen.insert(account.clone()) {
            found.push(HolderView {
                account,
                name,
                via: format!("role `{}`", member.role),
            });
        }
    }
    let Some(level) = catalog.level_of(permission) else {
        return Ok(found);
    };
    let mut through: Vec<(String, String)> = Vec::new();
    for binding in bindings::of_workspace(conn, access.workspace)
        .await
        .map_err(pg)?
        .iter()
        .filter(|b| b.grants(permission, level, scope))
    {
        match &binding.subject {
            Subject::Account(account) => {
                through.push((account.clone(), format!("binding `{}`", binding.id)));
            }
            Subject::Group(group) => {
                let name = group_name(conn, group).await?;
                let members: Vec<String> = sqlx::query_scalar(
                    "SELECT DISTINCT account_id FROM one_group_members WHERE group_id = $1
                      ORDER BY account_id",
                )
                .bind(group)
                .fetch_all(&mut *conn)
                .await
                .map_err(pg)?;
                for account in members {
                    through.push((
                        account,
                        format!("group `{name}` (binding `{}`)", binding.id),
                    ));
                }
            }
        }
    }
    through.retain(|(account, _)| !seen.contains(account));
    let ids: Vec<String> = through.iter().map(|(a, _)| a.clone()).collect();
    let names: BTreeMap<String, String> = sqlx::query_as::<_, (String, String)>(
        "SELECT id, name FROM one_accounts WHERE id = ANY($1) AND deleted_at IS NULL",
    )
    .bind(&ids)
    .fetch_all(&mut *conn)
    .await
    .map_err(pg)?
    .into_iter()
    .collect();
    for (account, via) in through {
        // A member is named as above; a service account by its own name.
        let Some(name) = shown
            .get(&account)
            .or_else(|| names.get(&account))
            .filter(|n| !n.is_empty())
        else {
            continue;
        };
        if seen.insert(account.clone()) {
            found.push(HolderView {
                name: name.clone(),
                account,
                via,
            });
        }
    }
    Ok(found)
}

// ── route ───────────────────────────────────────────────────────────────────

pub(crate) async fn check(
    State(deps): State<Deps>,
    CurrentPrincipal(principal): CurrentPrincipal,
    Path(team): Path<String>,
    Json(body): Json<CheckBody>,
) -> ApiResult<Json<Checked>> {
    let access = require(&deps, &principal, &team, "teams:read").await?;
    Ok(Json(check_in(&deps, &access, body).await?))
}

#[cfg(test)]
mod tests {
    use ever_one_core::AccessScope;
    use ever_one_tenancy::bindings::{Binding, Grant, ScopeRef, Subject};
    use ever_one_tenancy::levels::Preset;
    use serde_json::json;

    use super::{HolderView, allowed_by, binding_view, missing, scope_words};

    fn production() -> AccessScope {
        AccessScope {
            project: Some("prj_1".into()),
            project_slug: Some("shop".into()),
            environment: Some("env_1".into()),
            env_name: Some("production".into()),
            ..AccessScope::default()
        }
    }

    #[test]
    fn a_binding_is_named_with_the_checked_objects_names() {
        let binding = Binding {
            id: "rb_1".into(),
            subject: Subject::Group("grp_1".into()),
            grant: Grant::Preset(Preset::Developer),
            scope: ScopeRef::Project("prj_1".into()),
            condition: None,
        };
        assert_eq!(
            allowed_by(&binding, Some("ops"), &production()),
            "allowed by binding `rb_1` of group `ops` (developer on project `shop`)"
        );
        assert_eq!(
            binding_view(&binding),
            json!({ "id": "rb_1", "subject": { "group": "grp_1" },
                    "grant": { "preset": "developer" }, "scope": { "project": "prj_1" } })
        );
        let env = ScopeRef::Environment {
            id: "env_1".into(),
            project: "prj_1".into(),
        };
        assert_eq!(
            scope_words(&env, &production()),
            "environment `production` of `shop`"
        );
        // Another project's ids stay ids: the names known are the checked object's.
        assert_eq!(
            scope_words(&ScopeRef::Project("prj_2".into()), &production()),
            "project `prj_2`"
        );
        assert_eq!(
            scope_words(&ScopeRef::Workspace, &production()),
            "the workspace"
        );
    }

    #[test]
    fn a_refusal_names_ten_holders_and_counts_the_rest() {
        let holder = |n: usize| HolderView {
            account: format!("acc_{n}"),
            name: format!("p{n}"),
            via: "role `admin`".into(),
        };
        assert_eq!(
            missing("apps:deploy", "the workspace", &[]),
            "missing `apps:deploy` on the workspace"
        );
        assert_eq!(
            missing("apps:deploy", "the workspace", &[holder(1)]),
            "missing `apps:deploy` on the workspace; holders: p1 (role `admin`)"
        );
        let twelve: Vec<HolderView> = (1..=12).map(holder).collect();
        let text = missing("apps:deploy", "the workspace", &twelve);
        assert!(text.contains("p10 (role `admin`), and 2 more"), "{text}");
        assert!(!text.contains("p11"), "{text}");
        let ten: Vec<HolderView> = (1..=10).map(holder).collect();
        assert!(!missing("apps:deploy", "the workspace", &ten).contains("more"));
    }
}
