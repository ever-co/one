//! The live topic `previews:<workspace>` (spec 033 decision 24): one event per status a
//! group reaches, for the console and any subscriber with `previews:read`.
//!
//! Every status change already arms the pull-request feedback ([`crate::feedback::arm`]), and the
//! event is published there, in the change's own transaction: `preview.created` (made or updated,
//! `creating`), `preview.pending_approval`, `preview.ready`, `preview.failed`, `preview.limited`,
//! `preview.sleeping` and `preview.destroyed`. `destroying` publishes nothing: `destroyed`
//! follows. The payload holds names and states only: `id`, `project_id`, `ref_key`,
//! `status`, `trust` and `resources_count`, the number of instances it runs.

use ever_one_core::{OneError, PendingEvent};
use ever_one_db::{OutboxWriter, PgConnection};
use serde_json::json;

use crate::store;

/// What a lifecycle event carries to subscribers.
pub const FIELDS: &[&str] = &[
    "id",
    "project_id",
    "ref_key",
    "status",
    "trust",
    "resources_count",
];

/// The lifecycle events and their fields.
pub const EVENT_FIELDS: &[(&str, &[&str])] = &[
    ("preview.created", FIELDS),
    ("preview.pending_approval", FIELDS),
    ("preview.ready", FIELDS),
    ("preview.failed", FIELDS),
    ("preview.limited", FIELDS),
    ("preview.sleeping", FIELDS),
    ("preview.destroyed", FIELDS),
];

/// The event a status publishes, if any.
#[must_use]
pub fn event_of(status: &str) -> Option<&'static str> {
    Some(match status {
        "creating" => "preview.created",
        "pending_approval" => "preview.pending_approval",
        "ready" => "preview.ready",
        "failed" => "preview.failed",
        "limited" => "preview.limited",
        "sleeping" => "preview.sleeping",
        "destroyed" => "preview.destroyed",
        _ => return None,
    })
}

/// Publishes group `preview`'s status as it is now, in the caller's transaction.
///
/// # Errors
/// Storage failures.
pub(crate) async fn status_changed(conn: &mut PgConnection, preview: &str) -> Result<(), OneError> {
    let row: Option<(String, String, String, String, String, i64)> = sqlx::query_as(
        "SELECT p.workspace_id, p.project_id, p.ref_key, p.status, p.trust,
                (SELECT count(*) FROM p_previews.members m
                  WHERE m.preview_id = p.id AND m.instance_resource_id IS NOT NULL)
           FROM p_previews.previews p WHERE p.id = $1",
    )
    .bind(preview)
    .fetch_optional(&mut *conn)
    .await
    .map_err(store::pg)?;
    let Some((workspace, project_id, ref_key, status, trust, count)) = row else {
        return Ok(());
    };
    let Some(event) = event_of(&status) else {
        return Ok(());
    };
    OutboxWriter::append(
        conn,
        &PendingEvent::new(
            format!("previews:{workspace}"),
            event,
            json!({ "id": preview, "project_id": project_id, "ref_key": ref_key,
                    "status": status, "trust": trust, "resources_count": count }),
        ),
    )
    .await
    .map_err(OneError::from)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{EVENT_FIELDS, event_of};

    #[test]
    fn each_status_but_destroying_has_its_event() {
        for (status, event) in [
            ("creating", "preview.created"),
            ("pending_approval", "preview.pending_approval"),
            ("ready", "preview.ready"),
            ("failed", "preview.failed"),
            ("limited", "preview.limited"),
            ("sleeping", "preview.sleeping"),
            ("destroyed", "preview.destroyed"),
        ] {
            assert_eq!(event_of(status), Some(event));
            assert!(EVENT_FIELDS.iter().any(|(e, _)| *e == event), "{event}");
        }
        assert_eq!(event_of("destroying"), None);
    }
}
