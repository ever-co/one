//! Certificates a workspace uploads for its verified domains (spec 027 / H06 decision 9): kept
//! with the key sealed ([`crate::kept`]), served on every node that answers the host instead of an
//! ACME certificate, and warned about 30, 14 and 7 days before they end and when they end
//! (`certificate.expiring`, H17 events). An upload or a removal sends the resources bound to the
//! host their scopes again, so the nodes switch at once.

use ever_one_core::{OneError, Principal};
use serde_json::json;

use crate::Deps;
use crate::kept::{self, Listed};
use crate::ops::{Actor, Held, audit_and_publish, pg};

/// Keeps the certificate `chain_pem` with its key `key_pem` for the workspace's verified domain
/// `host` (a verified wildcard, or a host one label below one, too), replacing the one uploaded
/// before.
///
/// # Errors
/// `Invalid` for a host that is not a verified domain of the workspace, or a certificate the
/// store refuses ([`kept::upload`]); `NotConfigured` without the key ring; the store's.
pub(crate) async fn upload(
    deps: &Deps,
    actor: &Actor,
    host: &str,
    chain_pem: &str,
    key_pem: &str,
) -> Result<Listed, OneError> {
    let host = host.trim().to_ascii_lowercase();
    let mut conn = deps.pool.acquire().await.map_err(pg)?;
    let held = crate::ops::held(&mut conn, actor.workspace, &host).await?;
    drop(conn);
    if !matches!(held, Held::Verified(_)) {
        return Err(OneError::invalid(format!(
            "{host} is not a verified domain of the team (or one label below a verified wildcard): add and verify it first"
        )));
    }
    let uploaded = kept::upload(
        &deps.pool,
        deps.sealer.as_deref(),
        actor.workspace,
        &host,
        chain_pem,
        key_pem,
    )
    .await?;
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    audit_and_publish(
        &mut tx,
        &actor.principal,
        actor.workspace,
        "certificate.uploaded",
        &host,
        json!({
            "host": host,
            "not_after": uploaded.not_after.unix_timestamp(),
            "issuer": uploaded.issuer,
        }),
    )
    .await?;
    crate::refresh::queue_host(&mut tx, actor.workspace, &host).await?;
    tx.commit().await.map_err(pg)?;
    Ok(uploaded)
}

/// Keeps the certificate a plugin puts for the host of a resource it manages: for
/// that resource's process files only, never served on a route; the workloads that take the
/// host get it at once (their scopes go again). Its id.
///
/// # Errors
/// `Invalid` for a plugin or resource that is not named, or a certificate the store refuses;
/// `Conflict` for a host another plugin holds; `NotConfigured` without the key ring; the
/// store's.
pub(crate) async fn put_by_plugin(
    pool: &sqlx::PgPool,
    sealer: Option<&ever_one_crypto::Sealer>,
    put: &ever_one_edge_api::PluginCertificate,
) -> Result<String, OneError> {
    if put.plugin.trim().is_empty() || put.resource.trim().is_empty() {
        return Err(OneError::invalid(
            "a plugin's certificate names the plugin and the resource it is for",
        ));
    }
    let host = put.host.trim().to_ascii_lowercase();
    let Some(kept) = kept::put_by_plugin(pool, sealer, put).await? else {
        return Err(OneError::conflict(format!(
            "another plugin holds the certificate of {host}"
        )));
    };
    let mut tx = pool.begin().await.map_err(pg)?;
    audit_and_publish(
        &mut tx,
        &Principal::System,
        put.workspace,
        "certificate.put",
        &host,
        json!({
            "host": host,
            "plugin": put.plugin,
            "resource": put.resource,
            "not_after": kept.not_after.unix_timestamp(),
            "issuer": kept.issuer,
        }),
    )
    .await?;
    crate::refresh::queue_host(&mut tx, put.workspace, &host).await?;
    tx.commit().await.map_err(pg)?;
    Ok(kept.id)
}

/// Removes the certificate `plugin` put for `host`: the workloads that take the
/// host go back to the certificate One holds otherwise, or start no new process without one.
/// `false` when it put none.
///
/// # Errors
/// The store's.
pub(crate) async fn withdraw_by_plugin(
    pool: &sqlx::PgPool,
    workspace: ever_one_core::WorkspaceId,
    plugin: &str,
    host: &str,
) -> Result<bool, OneError> {
    let host = host.trim().to_ascii_lowercase();
    let Some(resource) = kept::withdraw_by_plugin(pool, workspace, plugin, &host).await? else {
        return Ok(false);
    };
    let mut tx = pool.begin().await.map_err(pg)?;
    audit_and_publish(
        &mut tx,
        &Principal::System,
        workspace,
        "certificate.withdrawn",
        &host,
        json!({ "host": host, "plugin": plugin, "resource": resource }),
    )
    .await?;
    crate::refresh::queue_host(&mut tx, workspace, &host).await?;
    tx.commit().await.map_err(pg)?;
    Ok(true)
}

/// Removes the certificate uploaded for `host`: its nodes go back to ACME.
///
/// # Errors
/// `NotFound` when none was uploaded; the store's.
pub(crate) async fn remove(deps: &Deps, actor: &Actor, host: &str) -> Result<(), OneError> {
    let host = host.trim().to_ascii_lowercase();
    if !kept::remove_uploaded(&deps.pool, actor.workspace, &host).await? {
        return Err(OneError::not_found(format!(
            "an uploaded certificate for {host}"
        )));
    }
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    audit_and_publish(
        &mut tx,
        &actor.principal,
        actor.workspace,
        "certificate.removed",
        &host,
        json!({ "host": host }),
    )
    .await?;
    crate::refresh::queue_host(&mut tx, actor.workspace, &host).await?;
    tx.commit().await.map_err(pg)?;
    Ok(())
}

/// Warns about the uploaded certificates that crossed a threshold since their last warning (one
/// event each); one that ended also sends its resources' scopes again, so their nodes go back to
/// ACME. How many warnings went out.
///
/// # Errors
/// The store's.
pub(crate) async fn warn_expiring(deps: &Deps) -> Result<usize, OneError> {
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    let due = kept::expiring(&mut tx).await?;
    for e in &due {
        audit_and_publish(
            &mut tx,
            &Principal::System,
            e.workspace,
            "certificate.expiring",
            &e.host,
            json!({ "host": e.host, "days": e.days, "days_left": e.left }),
        )
        .await?;
        if e.days == 0 {
            crate::refresh::queue_host(&mut tx, e.workspace, &e.host).await?;
        }
    }
    tx.commit().await.map_err(pg)?;
    Ok(due.len())
}
