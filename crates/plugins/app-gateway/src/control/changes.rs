//! An append-only history of proven local actions, separate from reports.
//! Only the ordinary policy publisher can acknowledge a change, after it
//! has incorporated the restriction. Nothing here issues a policy or grants
//! access, and no gateway person id is resolved into a workspace account.

use ever_one_app_gateway_api::changes::{Batch, Delivery, Effect, Entry};
use ever_one_app_gateway_api::{AppState, Person, PersonStatus, Policy};
use ever_one_core::OneError;
use serde_json::Value;
use sqlx::{Connection as _, PgConnection};

use super::{db_error, key_of};

fn invalid() -> OneError {
    OneError::internal("app-gateway: local changes need reconciliation")
}

/// Never commit half a batch. Lock the same row as the policy publisher
/// and re-check the key under that lock in case enrollment changed after
/// the link verified the proof.
pub(super) async fn receive(
    conn: &mut PgConnection,
    key: &str,
    batch: &Batch,
) -> Result<Delivery, OneError> {
    if !batch.valid_for(&batch.gateway) {
        return Ok(Delivery::Conflict);
    }
    let mut tx = conn.begin().await.map_err(|e| db_error(&e))?;
    let result = append(&mut tx, key, batch).await?;
    if result == Delivery::Stored {
        tx.commit().await.map_err(|e| db_error(&e))?;
    } else {
        tx.rollback().await.map_err(|e| db_error(&e))?;
    }
    Ok(result)
}

async fn append(conn: &mut PgConnection, key: &str, batch: &Batch) -> Result<Delivery, OneError> {
    let gateway = &batch.gateway;
    let active: Option<(String, String)> = sqlx::query_as(
        "SELECT workspace_id, target_id FROM p_app_gateway.gateways
         WHERE id = $1 AND removed_at IS NULL FOR UPDATE",
    )
    .bind(gateway)
    .fetch_optional(&mut *conn)
    .await
    .map_err(|e| db_error(&e))?;
    let Some((workspace, target)) = active else {
        return Ok(Delivery::Conflict);
    };
    if batch.workspace != format!("wks_{workspace}") || key_of(conn, gateway, key).await?.is_none()
    {
        return Ok(Delivery::Conflict);
    }
    if let Some(after) = &batch.after {
        let known: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM p_app_gateway.local_changes
             WHERE gateway_id = $1 AND number = $2 AND change_id = $3)",
        )
        .bind(gateway)
        .bind(i64::try_from(after.number).map_err(|_| invalid())?)
        .bind(&after.id)
        .fetch_one(&mut *conn)
        .await
        .map_err(|e| db_error(&e))?;
        if !known {
            return Ok(Delivery::Conflict);
        }
    }

    for entry in &batch.entries {
        let number = i64::try_from(entry.change.number).map_err(|_| invalid())?;
        let body = serde_json::to_value(entry).map_err(|_| invalid())?;
        let saved: Option<Value> = sqlx::query_scalar(
            "SELECT entry FROM p_app_gateway.local_changes
             WHERE gateway_id = $1 AND (number = $2 OR change_id = $3)",
        )
        .bind(gateway)
        .bind(number)
        .bind(&entry.change.id)
        .fetch_optional(&mut *conn)
        .await
        .map_err(|e| db_error(&e))?;
        if let Some(saved) = saved {
            if saved != body {
                return Ok(Delivery::Conflict);
            }
            continue;
        }
        if let Effect::Close { app, environment } = &entry.effect {
            let known: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM p_app_gateway.apps
                 WHERE gateway_id = $1 AND app_id = $2 AND environment = $3)",
            )
            .bind(gateway)
            .bind(app)
            .bind(environment)
            .fetch_one(&mut *conn)
            .await
            .map_err(|e| db_error(&e))?;
            if !known {
                return Ok(Delivery::Conflict);
            }
        }
        sqlx::query(
            "INSERT INTO p_app_gateway.local_changes
             (gateway_id, workspace_id, target_id, number, change_id, control_kid, entry)
             VALUES ($1, $2, $3, $4, $5, $6, $7)",
        )
        .bind(gateway)
        .bind(&workspace)
        .bind(&target)
        .bind(number)
        .bind(&entry.change.id)
        .bind(key)
        .bind(body)
        .execute(&mut *conn)
        .await
        .map_err(|e| db_error(&e))?;
    }
    Ok(Delivery::Stored)
}

/// Apply every hold, including those after an unacknowledgeable entry.
/// The signing transaction already holds the active gateway row. The key
/// that delivered a restriction need not still be the current one.
pub(crate) async fn restrict(
    conn: &mut PgConnection,
    workspace: &str,
    target: &str,
    policy: &mut Policy,
) -> Result<(), OneError> {
    // A replacement may have a different person namespace and a fresh
    // counter. Do not lose holds, copy them to strangers or transplant an
    // acknowledgement across installations.
    let predecessor: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM p_app_gateway.local_changes
         WHERE workspace_id = $1 AND target_id = $2 AND gateway_id <> $3)",
    )
    .bind(workspace)
    .bind(target)
    .bind(&policy.gateway)
    .fetch_one(&mut *conn)
    .await
    .map_err(|e| db_error(&e))?;
    if predecessor {
        return Err(invalid());
    }

    let mut last = 0_i64;
    let mut contiguous = true;
    policy.local_seen = None;
    loop {
        let page: Vec<(i64, String, Value)> = sqlx::query_as(
            "SELECT number, change_id, entry FROM p_app_gateway.local_changes
             WHERE gateway_id = $1 AND number > $2 ORDER BY number LIMIT 256",
        )
        .bind(&policy.gateway)
        .bind(last)
        .fetch_all(&mut *conn)
        .await
        .map_err(|e| db_error(&e))?;
        if page.is_empty() {
            return Ok(());
        }
        for (number, id, body) in page {
            let entry: Entry = serde_json::from_value(body).map_err(|_| invalid())?;
            if number != last + 1
                || !entry.valid()
                || i64::try_from(entry.change.number) != Ok(number)
                || entry.change.id != id
            {
                return Err(invalid());
            }
            last = number;
            contiguous &= incorporate(policy, &entry.effect);
            if contiguous {
                policy.local_seen = Some(entry.change);
            }
        }
    }
}

/// Return true only if this signed document enforces the effect.
fn incorporate(policy: &mut Policy, effect: &Effect) -> bool {
    match effect {
        Effect::Close { app, environment } => {
            let Some(entry) = policy
                .apps
                .iter_mut()
                .find(|item| &item.id == app && &item.environment == environment)
            else {
                // A withdrawn app has no entry to acknowledge. Keep the
                // closure so it still applies if the app returns.
                return false;
            };
            if entry.state != Some(AppState::Removed) {
                entry.state = Some(AppState::Off);
            }
        }
        Effect::Remove { person } | Effect::Pause { person } => {
            let status = if matches!(effect, Effect::Remove { .. }) {
                PersonStatus::Removed
            } else {
                PersonStatus::Paused
            };
            // Omitting an id could admit it through a source-wide right.
            // A negative entry grants nothing and is local to this gateway.
            if let Some(found) = policy.people.iter_mut().find(|item| &item.id == person) {
                if found.status != PersonStatus::Removed {
                    found.status = status;
                }
                found.groups.clear();
            } else {
                policy.people.push(Person {
                    id: person.clone(),
                    status,
                    groups: Vec::new(),
                });
            }
            for app in &mut policy.apps {
                app.grants.retain(|grant| &grant.subject != person);
            }
        }
        // A session ending has no representation in the policy. Local
        // resume must never authorize the control plane to lift a hold.
        Effect::Resume { .. } | Effect::EndSessions { .. } => return false,
    }
    true
}

#[cfg(test)]
mod tests;
