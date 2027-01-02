//! Transactional interval events for the simulator. The job reports an expiry.
//! It has no host, billing or client capability and cannot extend the interval.

use async_trait::async_trait;
use ever_one_core::{JobSpec, OneError, PendingEvent, WorkspaceId};
use ever_one_db::{OutboxWriter, PgPool, enqueue_job};
use ever_one_plugin_api::{JobHandler, JobOutcome};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::PgConnection;

use super::{Op, Simulation, funds, pg};

pub(crate) const OPENED: &str = "compute.simulation_opened";
pub(crate) const CLOSED: &str = "compute.simulation_closed";
pub(crate) const FIELDS: &[&str] = &[
    "mode",
    "id",
    "operationId",
    "kind",
    "at",
    "billedSeconds",
    "rateVersion",
    "currency",
    "accruedNanoUsd",
    "heldNanoUsd",
    "releasedNanoUsd",
];
const JOB: &str = "compute.finish_simulation";

pub(super) async fn clock(tx: &mut PgConnection) -> Result<i64, OneError> {
    sqlx::query_scalar("SELECT floor(extract(epoch FROM clock_timestamp()) * 1000000)::bigint")
        .fetch_one(tx)
        .await
        .map_err(pg)
}

pub(super) async fn save(
    tx: &mut PgConnection,
    workspace: &str,
    state: &Simulation,
) -> Result<(), OneError> {
    let saved =
        sqlx::query("UPDATE p_compute.rental_simulations SET journal=$2 WHERE workspace_id=$1")
            .bind(workspace)
            .bind(serde_json::to_value(state).map_err(OneError::internal)?)
            .execute(tx)
            .await
            .map_err(pg)?;
    if saved.rows_affected() != 1 {
        return Err(OneError::internal("missing simulation journal"));
    }
    Ok(())
}

async fn publish(
    tx: &mut PgConnection,
    workspace: &str,
    event: &str,
    data: Value,
) -> Result<(), OneError> {
    OutboxWriter::append(
        tx,
        &PendingEvent::new(format!("compute:{workspace}"), event, data),
    )
    .await
    .map_err(OneError::from)?;
    Ok(())
}

/// Only called on a first mutation under the workspace lock. A replay returns the
/// saved receipt without enqueueing another job or appending another event.
pub(super) async fn record(
    tx: &mut PgConnection,
    workspace: &str,
    state: &mut Simulation,
    op: Op,
    response: &Value,
    actor: &ever_one_core::Principal,
    now: i64,
) -> Result<(), OneError> {
    let withdrawing = matches!(op, Op::DecideApproval) && response["approval"] == "withdrawn";
    if !matches!(op, Op::Commit(_) | Op::Stop(_)) && !withdrawing {
        return Ok(());
    }
    let operation = response["operationId"]
        .as_str()
        .ok_or_else(|| OneError::internal("missing simulation operation"))?;
    if withdrawing {
        // A withdrawal can only precede the assignment receipt. No interval exists.
        funds::advance(tx, workspace, state, operation).await?;
    } else if matches!(op, Op::Commit(_)) {
        funds::reserve(tx, workspace, state, operation).await?;
        if state.reservation(operation).is_some() {
            let cutoff = state.bind_dispatch(operation, actor)?;
            super::placement::enqueue(tx, workspace, operation, cutoff).await?;
        } else {
            open(tx, workspace, state, operation).await?;
        }
    } else {
        if let Some(data) = state.closed(operation, now)? {
            publish(tx, workspace, CLOSED, data).await?;
        }
        funds::advance(tx, workspace, state, operation).await?;
    }
    Ok(())
}

pub(super) async fn open(
    tx: &mut PgConnection,
    workspace: &str,
    state: &mut Simulation,
    operation: &str,
) -> Result<(), OneError> {
    let (deadline, data) = state.opened(operation)?;
    funds::advance(tx, workspace, state, operation).await?;
    let payload = json!({"workspace":workspace,"operation":operation});
    enqueue_job(tx, &JobSpec::at(JOB, payload, deadline))
        .await
        .map_err(OneError::from)?;
    publish(tx, workspace, OPENED, data).await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Due {
    pub(super) workspace: WorkspaceId,
    pub(super) operation: String,
}

pub(crate) struct Finish(pub(crate) PgPool);

impl Finish {
    async fn finish(&self, due: Due) -> Result<(), OneError> {
        let workspace = due.workspace.to_string();
        let mut tx = self.0.begin().await.map_err(pg)?;
        let journal: Option<Value> = sqlx::query_scalar(
            "SELECT journal FROM p_compute.rental_simulations WHERE workspace_id=$1 FOR UPDATE",
        )
        .bind(&workspace)
        .fetch_optional(&mut *tx)
        .await
        .map_err(pg)?;
        if let Some(journal) = journal {
            let mut state: Simulation =
                serde_json::from_value(journal).map_err(OneError::internal)?;
            let now = clock(&mut tx).await?;
            // Worker completion is a separate transaction. The journal and event
            // commit together, so a crash before acknowledging the job is harmless.
            if let Some(data) = state.closed(&due.operation, now)? {
                funds::advance(&mut tx, &workspace, &state, &due.operation).await?;
                publish(&mut tx, &workspace, CLOSED, data).await?;
                save(&mut tx, &workspace, &state).await?;
            }
        }
        tx.commit().await.map_err(pg)
    }
}

#[async_trait]
impl JobHandler for Finish {
    fn kind(&self) -> &'static str {
        JOB
    }

    async fn run(&self, payload: Value) -> JobOutcome {
        let Ok(due) = serde_json::from_value(payload) else {
            return JobOutcome::Park("invalid simulation deadline job".into());
        };
        match self.finish(due).await {
            Ok(()) => JobOutcome::Done,
            Err(e) if e.is_retryable() => JobOutcome::Retry("simulation close pending".into()),
            Err(_) => JobOutcome::Park("could not close simulation interval".into()),
        }
    }
}
