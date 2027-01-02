//! Reservation store for test credit. The journal lock precedes every write.
//! Neither this module nor its tables can reach a payment or usage recorder.
use ever_one_core::OneError;
use serde_json::Value;
use sqlx::PgConnection;

use super::{Simulation, pg};

fn mismatch() -> OneError {
    OneError::internal("inconsistent simulation reservation")
}

/// Compare every operation, not just the net total. The workspace holds at
/// most 256 generations. SQL derives the committed amount independently from
/// the immutable rate and quantity. A missing row must never free credit.
pub(super) async fn check(
    tx: &mut PgConnection,
    workspace: &str,
    state: &Simulation,
    admitting: Option<&str>,
) -> Result<u64, OneError> {
    let (book, budget) = state.funding_book(admitting);
    let (actual, total): (Value, i64) = sqlx::query_as(
        "SELECT COALESCE(jsonb_object_agg(operation_id, to_jsonb(r) - 'workspace_id' - 'operation_id'), '{}'::jsonb),
                COALESCE(sum(committed_nano_usd), 0)::bigint
           FROM p_compute.rental_reservations r WHERE workspace_id=$1",
    )
    .bind(workspace)
    .fetch_one(tx)
    .await
    .map_err(pg)?;
    if actual != serde_json::to_value(book).map_err(OneError::internal)? {
        return Err(mismatch());
    }
    budget
        .checked_sub(total.try_into().map_err(|_| mismatch())?)
        .ok_or_else(mismatch)
}

pub(super) async fn reserve(
    tx: &mut PgConnection,
    workspace: &str,
    state: &Simulation,
    operation: &str,
) -> Result<(), OneError> {
    let row = state.funds(operation)?.ok_or_else(mismatch)?;
    // Always hold the full quote first. Immediate delivery can release the
    // excess of a storage ceiling in this very transaction.
    if check(tx, workspace, state, Some(operation)).await? < row.maximum_nano_usd {
        return Err(OneError::conflict("workspace simulation credit exhausted"));
    }
    sqlx::query(
        "INSERT INTO p_compute.rental_reservations
         (workspace_id, operation_id, quote_id, resource_id, rate_version, maximum_nano_usd,
          rate_nano_usd, duration_seconds, phase)
         VALUES ($1,$2,$3,$4,$5,$6,$7,$8,'reserved')",
    )
    .bind(workspace)
    .bind(operation)
    .bind(row.quote_id)
    .bind(row.resource_id)
    .bind(row.rate_version)
    .bind(i64::try_from(row.maximum_nano_usd).map_err(|_| mismatch())?)
    .bind(i64::try_from(row.rate_nano_usd).map_err(|_| mismatch())?)
    .bind(i64::from(row.duration_seconds))
    .execute(tx)
    .await
    .map_err(pg)?;
    Ok(())
}

/// Only the transaction that changes the journal can advance a reservation.
/// Failed placement and queued cancellation release without opening a meter.
pub(super) async fn advance(
    tx: &mut PgConnection,
    workspace: &str,
    state: &Simulation,
    operation: &str,
) -> Result<(), OneError> {
    let Some(row) = state.funds(operation)? else {
        return Ok(()); // A historical journal-only interval.
    };
    let previous = match row.phase {
        "delivered" | "cancelled" | "failed" => "reserved",
        "settled" => "delivered",
        _ => return Err(mismatch()),
    };
    let updated: Option<i64> = sqlx::query_scalar(
        "UPDATE p_compute.rental_reservations SET phase=$4, billed_seconds=$5
         WHERE workspace_id=$1 AND operation_id=$2 AND phase=$3 AND quote_id=$6
           AND resource_id=$7 AND rate_version=$8 AND maximum_nano_usd=$9
           AND rate_nano_usd=$10 AND duration_seconds=$11
         RETURNING committed_nano_usd",
    )
    .bind(workspace)
    .bind(operation)
    .bind(previous)
    .bind(row.phase)
    .bind(
        row.billed_seconds
            .map(i64::try_from)
            .transpose()
            .map_err(|_| mismatch())?,
    )
    .bind(row.quote_id)
    .bind(row.resource_id)
    .bind(row.rate_version)
    .bind(i64::try_from(row.maximum_nano_usd).map_err(|_| mismatch())?)
    .bind(i64::try_from(row.rate_nano_usd).map_err(|_| mismatch())?)
    .bind(i64::from(row.duration_seconds))
    .fetch_optional(tx)
    .await
    .map_err(pg)?;
    if updated != Some(i64::try_from(row.committed_nano_usd).map_err(|_| mismatch())?) {
        return Err(mismatch());
    }
    Ok(())
}
