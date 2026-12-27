//! Generic webhooks (spec 029 / H08 decision 21): `POST /v1/hooks/git/{hook}` for a Git server
//! that can call a URL but has no API to install a hook through.
//!
//! A hook belongs to one resource. Its secret is generated here, shown once when the hook is
//! created or rotated, and kept sealed. A call presents it as `X-Ever-Token`, or signs the body
//! with it (`X-Ever-Signature-256: sha256=<HMAC-SHA256>`). **The body is never trusted for the
//! commit**: a valid call only makes the resource's binding due for an immediate poll, and the
//! remote's own head decides (A-H08-11).
//!
//! Twenty calls that do not verify within ten minutes block the hook for fifteen: every call
//! then answers `429`, a valid one included, and the block is audited and published as a
//! security event.

use axum::Router;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::post;
use ever_one_core::{OneError, Principal, WorkspaceId};
use serde_json::{Value, json};

use crate::Deps;
use crate::ops::{Actor, audit, publish, rfc3339_now};
use crate::store;

/// Failed verifications, within the window, that block a hook.
pub(crate) const FAILURES_MAX: i32 = 20;
/// The window failures are counted in.
const WINDOW_MINUTES: i32 = 10;
/// How long a blocked hook answers `429`.
const BLOCK_MINUTES: i32 = 15;
/// What a hook's secret starts with, here and when a hook is installed on a Git host
/// (`provision`) (spec 081): the assistant's scrubbing hides it by its whole shape
/// (`ever_one_secrets_api::redact`). Secrets issued before have no prefix and keep working: a
/// call is checked against the whole secret, whatever its form.
pub(crate) const SECRET_PREFIX: &str = "oswh_";

/// A new hook secret: [`SECRET_PREFIX`] and 32 random bytes.
pub(crate) fn new_secret() -> String {
    format!("{SECRET_PREFIX}{}", ever_one_auth::tokens::generate())
}

fn hook_aad(id: &str) -> String {
    format!("sources:hook:{id}")
}

fn hook_url(deps: &Deps, id: &str) -> String {
    deps.public_url.join(&format!("/v1/hooks/git/{id}"))
}

/// The resource's binding, which the actor's workspace must own.
async fn binding_of(
    deps: &Deps,
    workspace: WorkspaceId,
    resource: &str,
) -> Result<store::Binding, OneError> {
    let mut conn = deps.pool.acquire().await.map_err(store::pg)?;
    store::binding_by_resource(&mut conn, Some(workspace), resource)
        .await?
        .ok_or_else(|| OneError::not_found("a Git source for this resource"))
}

/// `sources.hook_create` / `sources.hook_rotate`: the resource's generic webhook with a fresh
/// secret, shown this once.
pub(crate) async fn create_or_rotate(
    deps: &Deps,
    actor: &Actor,
    resource: &str,
    rotate: bool,
) -> Result<Value, OneError> {
    let binding = binding_of(deps, actor.workspace, resource).await?;
    let secret = new_secret();
    let mut tx = deps.pool.begin().await.map_err(store::pg)?;
    let existing = store::git_hook_of_resource(&mut tx, &binding.resource_id).await?;
    let id = match (&existing, rotate) {
        (Some(_), false) => {
            return Err(OneError::Conflict(
                "hook-exists: this resource already has a webhook; rotate its secret instead"
                    .into(),
            ));
        }
        (None, true) => return Err(OneError::not_found("a webhook for this resource")),
        (Some(hook), true) => hook.id.clone(),
        (None, false) => ever_one_resources_api::ids::new_id("hk"),
    };
    let sealed = deps
        .sealer
        .seal_str(&secret, &hook_aad(&id))
        .map_err(OneError::internal)?;
    store::put_git_hook(
        &mut tx,
        &id,
        &actor.workspace.to_string(),
        &binding.resource_id,
        &sealed,
    )
    .await?;
    audit(
        &mut tx,
        &actor.principal,
        actor.workspace,
        if rotate {
            "sources.hook_rotate"
        } else {
            "sources.hook_create"
        },
        &binding.resource_id,
        json!({ "hook": id }),
    )
    .await?;
    tx.commit().await.map_err(store::pg)?;
    Ok(json!({
        "id": id,
        "resource_id": binding.resource_id,
        "url": hook_url(deps, &id),
        // Shown once: it is sealed from here on.
        "secret": secret,
        "headers": ["X-Ever-Token", "X-Ever-Signature-256"],
    }))
}

/// What a call did.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Called {
    /// Verified: the binding is due for a poll now.
    Queued,
    /// Not verified (or no such hook).
    Refused,
    /// The hook is blocked.
    Blocked,
}

/// One call to a generic webhook.
///
/// # Errors
/// Storage failures.
pub(crate) async fn called(
    deps: &Deps,
    hook_id: &str,
    token: Option<&str>,
    signature: Option<&str>,
    body: &[u8],
) -> Result<Called, OneError> {
    let mut tx = deps.pool.begin().await.map_err(store::pg)?;
    // An unknown hook and a wrong secret answer alike.
    let Some(hook) = store::git_hook_for_call(&mut tx, hook_id).await? else {
        return Ok(Called::Refused);
    };
    if hook.blocked {
        return Ok(Called::Blocked);
    }
    let secret = hook
        .secret_sealed
        .as_deref()
        .and_then(|sealed| deps.sealer.open_str(sealed, &hook_aad(&hook.id)).ok());
    let verified = secret.as_deref().is_some_and(|secret| {
        token.is_some_and(|t| ever_one_auth::tokens::constant_time_eq(t, secret))
            || signature.is_some_and(|s| {
                s.starts_with("sha256=")
                    && ever_one_crypto::hmac_sha256_verify(secret.as_bytes(), body, s)
            })
    });
    let workspace: Option<WorkspaceId> = hook.workspace_id.parse().ok();
    let outcome = if verified {
        store::git_hook_verified(&mut tx, &hook.id).await?;
        if let Some(resource) = &hook.resource_id {
            store::poll_now(&mut tx, resource).await?;
        }
        Called::Queued
    } else {
        let blocked = store::git_hook_failed(
            &mut tx,
            &hook.id,
            WINDOW_MINUTES,
            FAILURES_MAX,
            BLOCK_MINUTES,
        )
        .await?;
        if let (true, Some(workspace)) = (blocked, workspace) {
            // A security event: someone is guessing at this hook's secret.
            let data = json!({ "resource_id": hook.resource_id, "kind": "git",
                               "health": "webhook_blocked", "at": rfc3339_now() });
            publish(&mut tx, workspace, "hook.blocked", data).await?;
            audit(
                &mut tx,
                &Principal::System,
                workspace,
                "sources.hook_blocked",
                hook.resource_id.as_deref().unwrap_or(&hook.id),
                json!({ "hook": hook.id, "failures": FAILURES_MAX,
                        "window_minutes": WINDOW_MINUTES, "blocked_minutes": BLOCK_MINUTES }),
            )
            .await?;
        }
        Called::Refused
    };
    tx.commit().await.map_err(store::pg)?;
    Ok(outcome)
}

async fn receive(
    State(deps): State<Deps>,
    Path(hook_id): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> (StatusCode, &'static str) {
    let header = |name: &str| headers.get(name).and_then(|v| v.to_str().ok());
    match called(
        &deps,
        &hook_id,
        header("x-ever-token"),
        header("x-ever-signature-256"),
        &body,
    )
    .await
    {
        Ok(Called::Queued) => (StatusCode::ACCEPTED, "queued"),
        Ok(Called::Refused) => (StatusCode::UNAUTHORIZED, "bad token"),
        Ok(Called::Blocked) => (StatusCode::TOO_MANY_REQUESTS, "blocked"),
        Err(error) => {
            tracing::warn!(%error, "sources: a generic webhook call failed");
            (StatusCode::INTERNAL_SERVER_ERROR, "not processed")
        }
    }
}

/// The hook route, at the platform's hook path (the plugin prefix's one exception).
pub(crate) fn root_router(deps: Deps) -> Router {
    Router::new()
        .route("/v1/hooks/git/{hook}", post(receive))
        .with_state(deps)
}

#[cfg(test)]
mod tests {
    use ever_one_secrets_api::redact::{KEY_LABEL, scrub_key_shapes};

    /// Spec 081: a new hook secret carries its prefix, and the assistant's scrubbing hides it
    /// by its whole shape.
    #[test]
    fn a_new_hook_secret_is_scrubbed_by_its_shape() {
        let secret = super::new_secret();
        assert!(secret.starts_with("oswh_"), "{secret}");
        assert_eq!(
            scrub_key_shapes(&format!("X-Ever-Token: {secret}")),
            format!("X-Ever-Token: {KEY_LABEL}")
        );
    }
}
