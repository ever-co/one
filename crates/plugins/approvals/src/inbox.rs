//! The browser-only answer surface. The action and tool adapters do not mint
//! browser proof. A pending review remains readable by authorized CLI users.
use super::{
    Access, ApiError, ApiResult, CurrentPrincipal, Deps, Json, OneError, Path, Principal, READ,
    State, environment_scope, pg, records,
};
use ever_one_core::Authorizer as _;
use serde_json::json;

async fn access(
    deps: &Deps,
    principal: &Principal,
    id: &str,
) -> ApiResult<(Access, records::Review)> {
    let access = Access::require_anywhere(&deps.pool, &deps.tenancy, principal, READ).await?;
    let review = {
        let mut conn = deps.pool.acquire().await.map_err(pg)?;
        records::read(&mut conn, access.workspace, id, false).await?
    };
    let scope = environment_scope(
        deps.catalog.clone(),
        access.workspace,
        review.environment_id.clone(),
    )
    .await?;
    deps.tenancy
        .authorize_scoped(principal, access.workspace, READ, &scope)
        .await?;
    Ok((access, review))
}

pub(super) async fn get(
    State(deps): State<Deps>,
    CurrentPrincipal(principal): CurrentPrincipal,
    Path(id): Path<String>,
) -> ApiResult<Json<records::Review>> {
    let (_, review) = access(&deps, &principal, &id).await?;
    Ok(Json(review))
}

pub(super) async fn answer(
    State(deps): State<Deps>,
    CurrentPrincipal(principal): CurrentPrincipal,
    Path(id): Path<String>,
    Json(body): Json<records::Answer>,
) -> ApiResult<Json<records::Review>> {
    if !principal.is_browser() {
        return Err(ApiError::from(OneError::Forbidden(
            "sign in through a browser to review".into(),
        )));
    }
    let (access, review) = access(&deps, &principal, &id).await?;
    let ws = access.workspace;
    let scope = environment_scope(deps.catalog.clone(), ws, review.environment_id.clone()).await?;
    let rule = deps.records.kinds.review(&review.question(ws)?)?;
    deps.tenancy
        .authorize_scoped(&principal, ws, rule.permission, &scope)
        .await?;
    let approver = deps
        .tenancy
        .approver(ws, access.account, principal.session())
        .await?;
    let who = records::Reviewer {
        principal: &principal,
        permission: rule.permission,
        person: approver.person,
    };
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    let decided = deps.records.answer(&mut tx, ws, &id, &who, &body).await?;
    ever_one_audit::record(
        &mut tx,
        &ever_one_audit::Entry::new(&access.principal, "approvals.answered")
            .in_workspace(ws)
            .target(format!("approval:{id}"))
            .scoped(scope)
            .data(
                json!({ "kind":decided.kind, "version":decided.version, "state":decided.state,
            "payload_hash":decided.payload_hash, "bound_to":decided.bound_to }),
            ),
    )
    .await
    .map_err(|e| ApiError::from(OneError::from(e)))?;
    tx.commit().await.map_err(pg)?;
    Ok(Json(decided))
}

/// A page of pending questions. A cursor only orders records, it never grants access.
#[derive(serde::Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub(super) struct Page {
    before: Option<String>,
}

pub(super) async fn list(
    State(deps): State<Deps>,
    CurrentPrincipal(principal): CurrentPrincipal,
    super::Query(page): super::Query<Page>,
) -> ApiResult<Json<serde_json::Value>> {
    use super::ScopeOf;
    use sqlx::Row as _;
    let access = Access::require_anywhere(&deps.pool, &deps.tenancy, &principal, READ).await?;
    let ws = access.workspace;
    let filter = deps.tenancy.visible(&principal, ws, READ).await?;
    let mut before = page.before;
    let mut visible = Vec::new();
    let mut scopes = std::collections::BTreeMap::new();
    loop {
        let rows = sqlx::query(
            "SELECT id,kind,environment_id,version,title,effect,state FROM p_approvals.requests
              WHERE workspace_id=$1 AND kind <> 'environment.action' AND session_only
                AND home IS NULL AND expires_at > now() AND state IN ('pending','changes_requested')
                AND ($2::text IS NULL OR id < $2) ORDER BY id DESC LIMIT 100",
        )
        .bind(ws.to_string())
        .bind(&before)
        .fetch_all(&deps.pool)
        .await
        .map_err(pg)?;
        if rows.is_empty() {
            return Ok(Json(json!({"items":visible, "next":null})));
        }
        for row in rows {
            let id: String = row.try_get("id").map_err(pg)?;
            let env: String = row.try_get("environment_id").map_err(pg)?;
            let allowed = if let Some(ok) = scopes.get(&env) {
                *ok
            } else {
                let ok = deps
                    .catalog
                    .access_scope(ws, ScopeOf::Environment(&env))
                    .await?
                    .is_some_and(|scope| filter.matches(&scope));
                scopes.insert(env.clone(), ok);
                ok
            };
            if allowed {
                if visible.len() == 50 {
                    let last = visible
                        .last()
                        .and_then(|v: &serde_json::Value| v["id"].as_str());
                    return Ok(Json(json!({"items":visible,"next":last})));
                }
                visible.push(json!({
                    "id":id, "environment_id":env, "version":row.try_get::<i32,_>("version").map_err(pg)?,
                    "kind":row.try_get::<String,_>("kind").map_err(pg)?,
                    "state":row.try_get::<String,_>("state").map_err(pg)?,
                    "effect":row.try_get::<String,_>("effect").map_err(pg)?,
                    "title":row.try_get::<String,_>("title").map_err(pg)?,
                }));
            }
            before = Some(id);
        }
    }
}
