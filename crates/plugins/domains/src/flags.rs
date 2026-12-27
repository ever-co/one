//! A route's maintenance flag (spec 027 / H06 decision 7a).
//!
//! While set, the edge answers every path of the route but its public ones with the maintenance
//! page (503 with `Retry-After`) without contacting upstreams, so it works while the workloads are
//! down. The flag is runtime state kept here per (resource, route), outside the release: setting
//! or clearing it queues `domains.edge-refresh` in the same transaction, which sends the
//! resource's scope to its nodes again. Nothing is rolled out.

use ever_one_core::{OneError, PendingEvent, WorkspaceId};
use ever_one_db::OutboxWriter;
use ever_one_edge_api::{Maintenance, RouteOwner};
use serde::Serialize;
use serde_json::{Value, json};
use sqlx::PgPool;

use crate::Deps;
use crate::ops::{Actor, pg};

/// `Retry-After` on the maintenance page, in seconds.
pub(crate) const RETRY_AFTER_S: u32 = 300;

/// The longest message a person may put on the page.
const MESSAGE_MAX: usize = 500;

fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

/// The installation's maintenance page, with the team's `message` when there is one.
pub(crate) fn page(message: Option<&str>) -> String {
    let said = message.map_or_else(
        || "We are working on it and will be back shortly.".to_owned(),
        escape,
    );
    format!(
        "<!doctype html><html lang=\"en\"><meta charset=\"utf-8\"><meta name=\"viewport\" \
         content=\"width=device-width\"><meta name=\"robots\" content=\"noindex\"><title>Down for \
         maintenance</title><body style=\"font-family:system-ui,sans-serif;max-width:32rem;margin:\
         4rem auto;padding:0 1rem;line-height:1.5\"><h1 style=\"font-size:1.25rem\">Down for \
         maintenance</h1><p>{said}</p></body></html>"
    )
}

/// What a person may write as the message: one line, at most [`MESSAGE_MAX`] characters.
fn message(text: Option<&str>) -> Result<Option<String>, OneError> {
    let Some(text) = text.map(str::trim).filter(|t| !t.is_empty()) else {
        return Ok(None);
    };
    if text.chars().count() > MESSAGE_MAX || text.chars().any(char::is_control) {
        return Err(OneError::invalid(format!(
            "the message is one line of at most {MESSAGE_MAX} characters"
        )));
    }
    Ok(Some(text.to_owned()))
}

/// The page `owner`'s route answers with while its flag is set (any instance of the resource).
///
/// # Errors
/// The store's.
pub(crate) async fn maintenance(
    pool: &PgPool,
    owner: &RouteOwner,
) -> Result<Option<Maintenance>, OneError> {
    let row: Option<(Option<String>,)> = sqlx::query_as(
        "SELECT message FROM p_domains.route_flags
          WHERE workspace_id = $1 AND resource_id = $2 AND route = $3 AND maintenance",
    )
    .bind(owner.workspace.to_string())
    .bind(&owner.resource)
    .bind(&owner.route)
    .fetch_optional(pool)
    .await
    .map_err(pg)?;
    Ok(row.map(|(message,)| Maintenance {
        page: page(message.as_deref()),
        retry_after_s: RETRY_AFTER_S,
    }))
}

/// A route's flag as `domains.routes` shows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct Flag {
    /// The team's message, when there is one.
    pub(crate) message: Option<String>,
    /// Who set it.
    pub(crate) set_by: String,
    /// When (RFC 3339).
    pub(crate) set_at: String,
}

/// The flag of `resource`'s route `route`, while set.
///
/// # Errors
/// The store's.
pub(crate) async fn flag(
    pool: &PgPool,
    workspace: WorkspaceId,
    resource: &str,
    route: &str,
) -> Result<Option<Flag>, OneError> {
    let row: Option<(Option<String>, String, String)> = sqlx::query_as(
        "SELECT message, set_by, to_char(set_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"')
           FROM p_domains.route_flags
          WHERE workspace_id = $1 AND resource_id = $2 AND route = $3 AND maintenance",
    )
    .bind(workspace.to_string())
    .bind(resource)
    .bind(route)
    .fetch_optional(pool)
    .await
    .map_err(pg)?;
    Ok(row.map(|(message, set_by, set_at)| Flag {
        message,
        set_by,
        set_at,
    }))
}

/// What `domains.maintenance` asks.
pub(crate) struct SetFlag<'a> {
    /// The resource (`res_…`).
    pub(crate) resource: &'a str,
    /// One route; every route of the resource when none.
    pub(crate) route: Option<&'a str>,
    /// Set (`true`) or clear.
    pub(crate) on: bool,
    /// The message on the page.
    pub(crate) message: Option<&'a str>,
}

/// Sets or clears the maintenance flag of a resource's route, or of all its routes, and queues
/// the refresh that sends its scope to its nodes again.
///
/// # Errors
/// `NotFound` for a resource the workspace does not have or a route it does not declare;
/// `Invalid` for a message that is not one short line or a resource without routes; the store's.
pub(crate) async fn set(deps: &Deps, actor: &Actor, ask: &SetFlag<'_>) -> Result<Value, OneError> {
    let message = if ask.on { message(ask.message)? } else { None };
    let snapshot = match &deps.specs {
        Some(specs) => specs.get(ask.resource).await?,
        None => None,
    }
    .filter(|r| r.workspace == actor.workspace && !r.deleted)
    .ok_or_else(|| OneError::not_found(format!("resource {}", ask.resource)))?;
    let declared: Vec<String> = snapshot
        .spec
        .get("routes")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|r| r.get("name").and_then(Value::as_str))
        .map(str::to_owned)
        .collect();
    let routes: Vec<String> = match ask.route {
        Some(route) if declared.iter().any(|d| d == route) => vec![route.to_owned()],
        Some(route) => {
            return Err(OneError::not_found(format!(
                "route `{route}` of resource {}",
                ask.resource
            )));
        }
        None if declared.is_empty() => {
            return Err(OneError::invalid(format!(
                "resource {} has no routes",
                ask.resource
            )));
        }
        None => declared,
    };
    let by = actor.account.to_string();
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    for route in &routes {
        sqlx::query(
            "INSERT INTO p_domains.route_flags
                 (workspace_id, environment_id, resource_id, route, maintenance, message, set_by)
             VALUES ($1, $2, $3, $4, $5, $6, $7)
             ON CONFLICT (resource_id, route) DO UPDATE
                SET maintenance = EXCLUDED.maintenance, message = EXCLUDED.message,
                    set_by = EXCLUDED.set_by, set_at = now()",
        )
        .bind(actor.workspace.to_string())
        .bind(&snapshot.environment_id)
        .bind(&snapshot.id)
        .bind(route)
        .bind(ask.on)
        .bind(&message)
        .bind(&by)
        .execute(&mut *tx)
        .await
        .map_err(pg)?;
    }
    let data = json!({ "resource": snapshot.id, "routes": routes, "maintenance": ask.on });
    ever_one_audit::record(
        &mut tx,
        &ever_one_audit::Entry::new(&actor.principal, "route.maintenance")
            .in_workspace(actor.workspace)
            .target(format!("resource:{}", snapshot.id))
            .data(data.clone()),
    )
    .await
    .map_err(OneError::from)?;
    OutboxWriter::append(
        &mut tx,
        &PendingEvent::new(
            format!("domains:{}", actor.workspace),
            "route.maintenance",
            data.clone(),
        ),
    )
    .await
    .map_err(OneError::from)?;
    crate::refresh::queue(
        &mut tx,
        actor.workspace,
        &snapshot.environment_id,
        &snapshot.id,
    )
    .await?;
    tx.commit().await.map_err(pg)?;
    Ok(data)
}

#[cfg(test)]
mod tests {
    use super::{message, page};

    /// The page carries the team's message as text, never as markup, and says it is not to
    /// be indexed; a message is one short line.
    #[test]
    fn the_maintenance_page_shows_the_message_as_text() {
        let shown = page(Some("Back at <b>5pm</b> & \"soon\""));
        assert!(shown.contains("Back at &lt;b&gt;5pm&lt;/b&gt; &amp; &quot;soon&quot;"));
        assert!(!shown.contains("<b>"));
        assert!(shown.contains("noindex"));
        assert!(page(None).contains("back shortly"));
        assert_eq!(message(Some("  ")).unwrap(), None);
        assert_eq!(
            message(Some(" Back soon ")).unwrap().as_deref(),
            Some("Back soon")
        );
        assert!(message(Some("two\nlines")).is_err());
        assert!(message(Some(&"x".repeat(501))).is_err());
    }
}
