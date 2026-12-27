//! Shared pieces of the plugin's operations: who acts, the workspace topic, events and audit.

use ever_one_core::{AccountId, OneError, PendingEvent, Principal, WorkspaceId};
use ever_one_db::OutboxWriter;
use serde_json::Value;
use sqlx::PgConnection;

/// Who acts, in which workspace.
#[derive(Debug, Clone)]
pub(crate) struct Actor {
    pub(crate) principal: Principal,
    pub(crate) account: Option<AccountId>,
    pub(crate) workspace: WorkspaceId,
}

impl Actor {
    pub(crate) fn account(&self) -> Result<AccountId, OneError> {
        self.account
            .ok_or_else(|| OneError::forbidden("sign in required"))
    }
}

/// The topic every change of a workspace's sources is published on.
pub(crate) fn topic(workspace: WorkspaceId) -> String {
    format!("sources:{workspace}")
}

/// Appends an event in the caller's transaction.
pub(crate) async fn publish(
    tx: &mut PgConnection,
    workspace: WorkspaceId,
    kind: &str,
    data: Value,
) -> Result<(), OneError> {
    OutboxWriter::append(tx, &PendingEvent::new(topic(workspace), kind, data))
        .await
        .map_err(OneError::from)?;
    Ok(())
}

/// Records an audit entry in the caller's transaction.
pub(crate) async fn audit(
    tx: &mut PgConnection,
    principal: &Principal,
    workspace: WorkspaceId,
    action: &str,
    target: &str,
    data: Value,
) -> Result<(), OneError> {
    ever_one_audit::record(
        tx,
        &ever_one_audit::Entry::new(principal, action)
            .in_workspace(workspace)
            .target(target.to_owned())
            .data(data),
    )
    .await
    .map_err(OneError::from)?;
    Ok(())
}

/// Now, as RFC 3339.
pub(crate) fn rfc3339_now() -> String {
    time::OffsetDateTime::now_utc()
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_default()
}

/// A commit id's first 12 characters (what the topic shows).
pub(crate) fn short(sha: &str) -> String {
    sha.chars().take(12).collect()
}
