//! Freeze overrides (spec 044 / H23 decision 21): an admin of an environment lifts its freezes for
//! a while, with a typed reason. The rule's approvals are still asked for; only the freeze stops
//! refusing.

use ever_one_core::{OneError, WorkspaceId};
use serde::Serialize;
use sqlx::{PgConnection, Row};
use time::OffsetDateTime;

use crate::rules::{self, Rule};

/// The longest an override lasts, in minutes (a day).
pub const MAX_MINUTES: u32 = 1440;

/// How long an override lasts when the request names no time.
pub const DEFAULT_MINUTES: u32 = 60;

fn pg(e: sqlx::Error) -> OneError {
    OneError::from(ever_one_db::DbError::sql(e))
}

/// An override.
#[derive(Debug, Clone, Serialize)]
pub struct Override {
    /// `ovr_<ulid>`.
    pub id: String,
    /// The environment.
    pub environment_id: String,
    /// Why.
    pub reason: String,
    /// Who.
    pub created_by: String,
    /// When.
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
    /// Until when the freezes refuse nothing.
    #[serde(with = "time::serde::rfc3339")]
    pub until: OffsetDateTime,
}

fn read(r: &sqlx::postgres::PgRow) -> Result<Override, OneError> {
    Ok(Override {
        id: r.try_get("id").map_err(pg)?,
        environment_id: r.try_get("environment_id").map_err(pg)?,
        reason: r.try_get("reason").map_err(pg)?,
        created_by: r.try_get("created_by").map_err(pg)?,
        created_at: r.try_get("created_at").map_err(pg)?,
        until: r.try_get("until").map_err(pg)?,
    })
}

/// The override of `environment` in force at `now`, if any (the one that lasts longest).
///
/// # Errors
/// Storage failures.
pub async fn open(
    conn: &mut PgConnection,
    workspace: WorkspaceId,
    environment: &str,
    now: OffsetDateTime,
) -> Result<Option<Override>, OneError> {
    let row = sqlx::query(
        "SELECT id, environment_id, reason, created_by, created_at, until
           FROM p_approvals.overrides
          WHERE workspace_id = $1 AND environment_id = $2 AND created_at <= $3 AND until > $3
          ORDER BY until DESC LIMIT 1",
    )
    .bind(workspace.to_string())
    .bind(environment)
    .bind(now)
    .fetch_optional(&mut *conn)
    .await
    .map_err(pg)?;
    row.as_ref().map(read).transpose()
}

/// Records an override of `environment`'s freezes for `minutes`.
///
/// # Errors
/// Storage failures.
pub async fn create(
    conn: &mut PgConnection,
    workspace: WorkspaceId,
    environment: &str,
    reason: &str,
    by: &str,
    minutes: u32,
) -> Result<Override, OneError> {
    let id = format!("ovr_{}", ulid::Ulid::new().to_string().to_lowercase());
    let row = sqlx::query(
        "INSERT INTO p_approvals.overrides
             (id, workspace_id, environment_id, reason, created_by, until)
         VALUES ($1, $2, $3, $4, $5, now() + make_interval(mins => $6))
         RETURNING id, environment_id, reason, created_by, created_at, until",
    )
    .bind(&id)
    .bind(workspace.to_string())
    .bind(environment)
    .bind(reason)
    .bind(by)
    .bind(i32::try_from(minutes).unwrap_or(i32::MAX))
    .fetch_one(&mut *conn)
    .await
    .map_err(pg)?;
    read(&row)
}

/// The rule of `environment` as it holds at `now`: its freezes dropped while an override is in
/// force. `None` without a rule.
///
/// # Errors
/// Storage failures.
pub async fn rule_in_force(
    conn: &mut PgConnection,
    workspace: WorkspaceId,
    environment: &str,
    now: OffsetDateTime,
) -> Result<Option<Rule>, OneError> {
    let Some(stored) = rules::get(conn, workspace, environment).await? else {
        return Ok(None);
    };
    let mut rule = stored.rule;
    if rule.frozen_at(now).is_some() && open(conn, workspace, environment, now).await?.is_some() {
        rule.freeze.clear();
    }
    Ok(Some(rule))
}

/// How long an override lasts, in minutes: `requested`, or [`DEFAULT_MINUTES`].
///
/// # Errors
/// Outside 1 to [`MAX_MINUTES`].
pub fn minutes(requested: Option<u32>) -> Result<u32, OneError> {
    let minutes = requested.unwrap_or(DEFAULT_MINUTES);
    if (1..=MAX_MINUTES).contains(&minutes) {
        Ok(minutes)
    } else {
        Err(OneError::invalid("an override lasts 1 to 1,440 minutes"))
    }
}

/// Publishes `approval.overridden` for a freeze override on its workspace's approvals topic.
///
/// # Errors
/// Storage failures.
pub async fn announce(
    conn: &mut PgConnection,
    workspace: WorkspaceId,
    o: &Override,
) -> Result<(), OneError> {
    ever_one_db::OutboxWriter::append(
        conn,
        &ever_one_core::PendingEvent::new(
            format!("approvals:{workspace}"),
            "approval.overridden",
            serde_json::json!({
                "id": o.id,
                "environment_id": o.environment_id,
                "action": "freeze",
                "subject": format!("environment:{}", o.environment_id),
                "state": "overridden",
                "requested_by": o.created_by,
            }),
        ),
    )
    .await
    .map(|_| ())
    .map_err(OneError::from)
}
