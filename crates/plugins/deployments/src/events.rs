//! A resource deployment's lifecycle events (spec 031 decision 24): `deployment.<event>` on the
//! topic `deployments:<workspace>`, beside `deployment.updated`, each carrying only the
//! allow-listed [`FIELDS`]. A pipeline's row moving from one status to another announces what
//! [`on_move`] says; H17 sends notifications from them.

use ever_one_core::{OneError, WorkspaceId};
use ever_one_db::PgConnection;
use serde_json::{Value, json};

use crate::Deps;
use crate::store::Deployment;

/// The fields a lifecycle event carries, and the only ones a subscriber sees.
pub(crate) const FIELDS: &[&str] = &[
    "id",
    "resource_id",
    "project_id",
    "environment_id",
    "release_id",
    "status",
    "trigger",
    "phase",
    "commit_short",
    "at",
];

/// Every lifecycle event, as published (the allow-list's tests read it).
#[cfg(test)]
pub(crate) const EVENTS: &[&str] = &[
    QUEUED,
    "deployment.started",
    "deployment.waiting_approval",
    "deployment.approved",
    "deployment.rejected",
    "deployment.succeeded",
    "deployment.failed",
    "deployment.rolled_back",
    ROLLBACK_FAILED,
    "deployment.canceled",
    "deployment.superseded",
    "deployment.skipped",
];

/// A pipeline's row was made.
pub(crate) const QUEUED: &str = "deployment.queued";
/// A resource runs another release now: published with the release pointer, in its order (spec
/// 089 / H68 decision 6). Not a lifecycle event; the App document in force follows it.
pub(crate) const RELEASED: &str = "deployment.released";
/// What a subscriber sees of [`RELEASED`]; the platform's own consumers also read `commit`.
pub(crate) const RELEASED_FIELDS: &[&str] = &[
    "id",
    "resource_id",
    "release_id",
    "commit_short",
    "rolled_back",
    "at",
];
/// The automatic rollback after a failure did not bring the previous release back.
pub(crate) const ROLLBACK_FAILED: &str = "deployment.rollback_failed";

/// Statuses a pipeline works in.
fn working(status: &str) -> bool {
    matches!(
        status,
        "building" | "releasing" | "deploying" | "waiting_approval"
    )
}

/// The events a pipeline's row announces when its status moves from `was` to `now`, in order.
pub(crate) fn on_move(was: Option<&str>, now: &str) -> Vec<&'static str> {
    if was == Some(now) {
        return Vec::new();
    }
    let mut out = Vec::new();
    if was == Some("queued") && working(now) {
        out.push("deployment.started");
    }
    if was == Some("waiting_approval") && working(now) {
        out.push("deployment.approved");
    }
    out.extend(match now {
        "waiting_approval" => Some("deployment.waiting_approval"),
        "rejected" => Some("deployment.rejected"),
        "ready" => Some("deployment.succeeded"),
        "error" => Some("deployment.failed"),
        "rolled_back" => Some("deployment.rolled_back"),
        "canceled" => Some("deployment.canceled"),
        "superseded" => Some("deployment.superseded"),
        "skipped" => Some("deployment.skipped"),
        _ => None,
    });
    out
}

/// An event's data: the allow-listed fields of `d`. `phase` is the step it moved in (the row's
/// last phase when `None`).
pub(crate) fn data(d: &Deployment, environment_id: Option<&str>, phase: Option<&str>) -> Value {
    let phase = phase.map(str::to_owned).or_else(|| {
        d.phases
            .as_array()
            .and_then(|p| p.last())
            .and_then(|p| p.get("label"))
            .and_then(Value::as_str)
            .map(str::to_owned)
    });
    json!({
        "id": d.id,
        "resource_id": d.resource_id,
        "project_id": d.project_id,
        "environment_id": environment_id,
        "release_id": d.release_id,
        "status": d.status,
        "trigger": d.trigger,
        "phase": phase,
        "commit_short": d.commit.as_deref().map(|c| c.chars().take(7).collect::<String>()),
        "at": now(),
    })
}

/// [`RELEASED`]'s data: the deployment, the resource, the release it runs now and the commit that
/// release was built from (`None`: an image built elsewhere).
pub(crate) fn released(
    deployment: &str,
    resource: &str,
    release: &str,
    commit: Option<&str>,
    rolled_back: bool,
) -> Value {
    json!({
        "id": deployment,
        "resource_id": resource,
        "release_id": release,
        "commit": commit,
        "commit_short": commit.map(|c| c.chars().take(7).collect::<String>()),
        "rolled_back": rolled_back,
        "at": now(),
    })
}

fn now() -> String {
    time::OffsetDateTime::now_utc()
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_default()
}

/// The environment a resource is in (`None` once it is gone).
pub(crate) async fn environment_of(deps: &Deps, resource: Option<&str>) -> Option<String> {
    let resource = resource?;
    deps.specs
        .get(resource)
        .await
        .ok()
        .flatten()
        .map(|r| r.environment_id)
}

/// Publishes what the move of `d` from `was` announces, in the caller's transaction (the
/// resource's environment is read only when there is something to say).
pub(crate) async fn moved(
    conn: &mut PgConnection,
    deps: &Deps,
    workspace: WorkspaceId,
    was: Option<&str>,
    d: &Deployment,
    phase: Option<&str>,
) -> Result<(), OneError> {
    let events = on_move(was, &d.status);
    if events.is_empty() {
        return Ok(());
    }
    let environment = environment_of(deps, d.resource_id.as_deref()).await;
    for event in events {
        crate::publish(
            conn,
            workspace,
            event,
            data(d, environment.as_deref(), phase),
        )
        .await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{EVENTS, FIELDS, on_move};

    #[test]
    fn each_move_announces_what_decision_24_names() {
        assert_eq!(on_move(Some("queued"), "building"), ["deployment.started"]);
        assert_eq!(
            on_move(Some("queued"), "waiting_approval"),
            ["deployment.started", "deployment.waiting_approval"]
        );
        assert_eq!(
            on_move(Some("waiting_approval"), "releasing"),
            ["deployment.approved"]
        );
        assert_eq!(
            on_move(Some("waiting_approval"), "rejected"),
            ["deployment.rejected"]
        );
        assert_eq!(
            on_move(Some("deploying"), "ready"),
            ["deployment.succeeded"]
        );
        assert_eq!(on_move(Some("building"), "error"), ["deployment.failed"]);
        assert_eq!(
            on_move(Some("deploying"), "rolled_back"),
            ["deployment.rolled_back"]
        );
        assert_eq!(on_move(Some("queued"), "canceled"), ["deployment.canceled"]);
        assert_eq!(
            on_move(Some("queued"), "superseded"),
            ["deployment.superseded"]
        );
        assert_eq!(on_move(Some("building"), "skipped"), ["deployment.skipped"]);
        // A step inside one status, or a move between working statuses, announces nothing.
        assert_eq!(on_move(Some("building"), "building"), [] as [&str; 0]);
        assert_eq!(on_move(Some("building"), "releasing"), [] as [&str; 0]);
        // Every name it can return is a listed event.
        for (was, now) in [
            ("queued", "building"),
            ("waiting_approval", "deploying"),
            ("deploying", "ready"),
        ] {
            for e in on_move(Some(was), now) {
                assert!(EVENTS.contains(&e), "{e}");
            }
        }
        assert_eq!(FIELDS.len(), 10);
    }
}
