//! The OAuth application flow of a connection (spec 029 / H08 decision 10): a person authorizes
//! the workspace's application on its host (`sources.authorize` answers the page), the host sends
//! them back to `/v1/sources/oauth/callback` with a code, and the grant the code is exchanged for
//! becomes the connection's credential. The round trip's state is single use, expires in ten
//! minutes, carries a PKCE verifier, and belongs to the person who started it.

use ever_one_core::{OneError, Principal};
use ever_one_tenancy::Access;
use serde_json::{Value, json};
use time::OffsetDateTime;

use crate::Deps;
use crate::connections;
use crate::ops::Actor;
use crate::store;

/// Where a host sends the person back: the callback a workspace registers with its application.
pub(crate) const CALLBACK_PATH: &str = "/v1/sources/oauth/callback";
/// Where the console lists connections.
pub(crate) const SETTINGS: &str = "/settings/git";
/// How long a person has to authorize (the round trip's state lives as long).
const AUTHORIZE_WITHIN_S: u64 = 600;

/// The callback's absolute address on this installation.
pub(crate) fn redirect_uri(deps: &Deps) -> String {
    deps.public_url.join(CALLBACK_PATH)
}

/// The round trip's tag in the shared OAuth state table: the workspace and the connection.
fn tag(workspace: &str, connection: &str) -> String {
    format!("sources:{workspace}:{connection}")
}

/// `sources.authorize`: the host's page where a person authorizes the connection's application.
pub(crate) async fn authorize(
    deps: &Deps,
    actor: &Actor,
    id: &str,
    redirect: Option<&str>,
) -> Result<Value, OneError> {
    let account = actor.account()?;
    let row = {
        let mut conn = deps.pool.acquire().await.map_err(store::pg)?;
        store::connection_by_id(&mut conn, actor.workspace, id, false).await?
    }
    .ok_or_else(|| OneError::not_found("connection"))?;
    if row.kind != "oauth_app" {
        return Err(OneError::invalid(format!(
            "unsupported-kind: only an oauth_app connection is authorized, not `{}`",
            row.kind
        )));
    }
    let provider = connections::provider(deps, &row.host)?;
    let cx = connections::cx(deps, &row)?;
    let back = ever_one_auth::login::safe_redirect(redirect);
    let (state, verifier) = {
        let mut conn = deps.pool.acquire().await.map_err(store::pg)?;
        ever_one_auth::oauth_state::put(
            &mut conn,
            &tag(&row.workspace_id, &row.id),
            back.as_deref(),
            Some(account),
            OffsetDateTime::now_utc(),
        )
        .await
        .map_err(OneError::from)?
    };
    let url = provider
        .oauth_authorize_url(
            &cx,
            &redirect_uri(deps),
            &state,
            &ever_one_auth::tokens::pkce_challenge(&verifier),
        )?
        .ok_or_else(|| {
            OneError::invalid(format!(
                "unsupported-kind: {} has no OAuth application flow",
                provider.label()
            ))
        })?;
    Ok(json!({
        "connection": row.id,
        "url": url,
        "redirect_uri": redirect_uri(deps),
        "expires_in": AUTHORIZE_WITHIN_S,
    }))
}

/// The host's answer at the callback: where to send the person (`Ok`), or a message for the
/// connections page (`Err`).
pub(crate) async fn callback(
    deps: &Deps,
    principal: &Principal,
    code: Option<String>,
    state: Option<String>,
    error: Option<String>,
) -> Result<String, String> {
    if let Some(error) = error {
        return Err(format!("the host declined: {error}"));
    }
    let (Some(code), Some(state)) = (code, state) else {
        return Err("the host's answer was incomplete".into());
    };
    let expired = || "this authorization expired: start it again".to_owned();
    let taken = {
        let mut conn = deps.pool.acquire().await.map_err(|e| e.to_string())?;
        ever_one_auth::oauth_state::take(&mut conn, &state, OffsetDateTime::now_utc())
            .await
            .map_err(|e| e.to_string())?
    }
    .ok_or_else(expired)?;
    let (workspace, id) = taken
        .provider
        .strip_prefix("sources:")
        .and_then(|t| t.split_once(':'))
        .ok_or_else(expired)?;
    let started_by = taken.link_account.ok_or_else(expired)?;
    if principal.account() != Some(started_by) {
        return Err("sign in as the person who started the authorization, then try again".into());
    }
    // The person still manages the workspace's connections, in that workspace.
    let access = Access::require(&deps.pool, &deps.tenancy, principal, "sources:manage")
        .await
        .map_err(|e| e.to_string())?;
    if access.workspace.to_string() != workspace {
        return Err(
            "switch to the connection's workspace, then start the authorization again".into(),
        );
    }
    let actor = Actor {
        account: access.principal.account(),
        principal: access.principal,
        workspace: access.workspace,
    };
    let row = connections::authorized(deps, &actor, id, &code, &taken.verifier)
        .await
        .map_err(|e| e.to_string())?;
    Ok(taken
        .redirect
        .unwrap_or_else(|| format!("{SETTINGS}?connection={}", row.id)))
}
