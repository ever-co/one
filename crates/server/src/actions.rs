//! `GET /v1/actions` and `POST /v1/actions/{name}` — every plugin action over HTTP.
//!
//! The same registry the assistant uses: an API-key client, the `0` CLI or a script can list what
//! it may do in the active workspace and invoke it by name, with the same permission check.

use axum::Json;
use axum::extract::{Path, State};
use ever_one_core::Principal;
use ever_one_http_api::{ApiError, ApiResult, SignedIn};
use ever_one_plugin_api::{ActionContext, ActionInfo, invoke};
use ever_one_tenancy::TenancyAuthorizer;
use serde::Deserialize;

use crate::app::AppState;

/// What the principal may invoke in its active workspace.
pub(crate) async fn list(
    State(state): State<AppState>,
    signed_in: SignedIn,
) -> ApiResult<Json<Vec<ActionInfo>>> {
    let workspace = ever_one_tenancy::active_workspace(&state.pool, &signed_in.principal).await?;
    // Spec 044 / H23: what the person holds anywhere; each call is checked on its object.
    let granted = state
        .tenancy
        .held_anywhere(workspace, signed_in.account)
        .await?
        .unwrap_or_default();
    let narrowed = key_scopes(&state.tenancy, &signed_in.principal, &state).await?;
    Ok(Json(
        state
            .actions
            .discover(
                &state.tenancy,
                &ActionContext {
                    principal: signed_in.principal,
                    workspace,
                },
                &granted,
                narrowed.as_deref(),
            )
            .await?
            .iter()
            .map(|a| ActionInfo::of(a.as_ref()))
            .collect(),
    ))
}

/// An API key's scope list, when it has one (an empty list means "everything the owner can do").
async fn key_scopes(
    _tenancy: &TenancyAuthorizer,
    principal: &Principal,
    state: &AppState,
) -> ApiResult<Option<Vec<String>>> {
    let Principal::ApiKey { key, .. } = principal else {
        return Ok(None);
    };
    // Mapped like every other handler's errors: the database's own text never reaches a client.
    let mut conn =
        state.pool.acquire().await.map_err(|e| {
            ApiError::from(ever_one_core::OneError::from(ever_one_db::DbError::sql(e)))
        })?;
    let scopes = ever_one_auth::api_keys::scopes(&mut conn, key)
        .await
        .map_err(|e| ApiError::from(ever_one_core::OneError::from(e)))?;
    Ok((!scopes.is_empty()).then_some(scopes))
}

#[derive(Deserialize)]
pub(crate) struct Invocation {
    #[serde(default)]
    input: serde_json::Value,
}

/// Invokes one action in the principal's active workspace.
pub(crate) async fn run(
    State(state): State<AppState>,
    signed_in: SignedIn,
    Path(name): Path<String>,
    Json(body): Json<Invocation>,
) -> ApiResult<Json<serde_json::Value>> {
    let workspace = ever_one_tenancy::active_workspace(&state.pool, &signed_in.principal).await?;
    let cx = ActionContext {
        principal: signed_in.principal.clone(),
        workspace,
    };
    let input = if body.input.is_null() {
        serde_json::json!({})
    } else {
        body.input
    };
    Ok(Json(
        invoke(&state.actions, &state.tenancy, &cx, &name, input).await?,
    ))
}
