//! The simulator's durable handoff. Placement owns one receipt per operation.
//! Only confirmation can open an interval. Neither job has a host driver.
use async_trait::async_trait;
use ever_one_core::{JobSpec, OneError, Principal, WorkspaceId};
use ever_one_db::{PgPool, enqueue_job};
use ever_one_plugin_api::{JobHandler, JobOutcome};
use ever_one_tenancy::TenancyAuthorizer;
use serde_json::{Value, json};
use sqlx::PgConnection;
use time::OffsetDateTime;

use super::{
    AgentLimits, Simulation,
    events::{self, Due},
    funds, pg,
};

const PLACE: &str = "compute.place_simulation";
const CONFIRM: &str = "compute.confirm_simulation";

pub(super) async fn enqueue(
    tx: &mut PgConnection,
    workspace: &str,
    operation: &str,
    cutoff: i64,
) -> Result<(), OneError> {
    let payload = json!({"workspace":workspace,"operation":operation});
    let deadline = OffsetDateTime::from_unix_timestamp_nanos(i128::from(cutoff) * 1000)
        .map_err(OneError::internal)?;
    // The second attempt releases an unplaced reservation or recovers a receipt
    // whose confirmation was lost. It cannot deliver at or after the cutoff.
    for job in [
        JobSpec::now(PLACE, payload.clone()),
        JobSpec::at(PLACE, payload, deadline),
    ] {
        enqueue_job(tx, &job).await.map_err(OneError::from)?;
    }
    Ok(())
}

async fn locked(tx: &mut PgConnection, workspace: &str) -> Result<Simulation, OneError> {
    let journal: Option<Value> = sqlx::query_scalar(
        "SELECT journal FROM p_compute.rental_simulations WHERE workspace_id=$1 FOR UPDATE",
    )
    .bind(workspace)
    .fetch_optional(tx)
    .await
    .map_err(pg)?;
    Ok(journal
        .map(serde_json::from_value)
        .transpose()
        .map_err(OneError::internal)?
        .unwrap_or_default())
}

async fn receipt(
    tx: &mut PgConnection,
    workspace: &str,
    operation: &str,
) -> Result<Option<(String, i64)>, OneError> {
    sqlx::query_as(
        "SELECT resource_id,started_us FROM p_compute.rental_placements
         WHERE workspace_id=$1 AND operation_id=$2",
    )
    .bind(workspace)
    .bind(operation)
    .fetch_optional(tx)
    .await
    .map_err(pg)
}

pub(super) async fn reconcile(
    tx: &mut PgConnection,
    workspace: &str,
    state: &mut Simulation,
    operation: &str,
    now: i64,
) -> Result<(), OneError> {
    if state.reservation(operation).is_some()
        && let Some((id, started)) = receipt(tx, workspace, operation).await?
        && state.confirm_placement(operation, &id, started, now)?
    {
        events::open(tx, workspace, state, operation).await?;
        events::save(tx, workspace, state).await?;
    }
    Ok(())
}

fn outcome(result: Result<(), OneError>) -> JobOutcome {
    match result {
        Ok(()) => JobOutcome::Done,
        Err(e) if e.is_retryable() => JobOutcome::Retry("simulation delivery pending".into()),
        Err(_) => JobOutcome::Park("inconsistent simulation delivery".into()),
    }
}

fn granted(result: Result<(), OneError>) -> Result<bool, OneError> {
    match result {
        Ok(()) => Ok(true),
        Err(
            OneError::Forbidden(_)
            | OneError::NotFound(_)
            | OneError::SsoRequired(_)
            | OneError::SecondFactorRequired,
        ) => Ok(false),
        Err(error) => Err(error),
    }
}

pub(crate) struct Place {
    pool: PgPool,
    tenancy: TenancyAuthorizer,
    enabled: bool,
    approval: bool,
    limits: Option<AgentLimits>,
}

impl Place {
    pub(crate) fn new(
        pool: PgPool,
        tenancy: TenancyAuthorizer,
        enabled: bool,
        approval: bool,
        limits: Option<AgentLimits>,
    ) -> Self {
        Self {
            pool,
            tenancy,
            enabled,
            approval,
            limits,
        }
    }

    async fn allowed(&self, actor: &Principal, workspace: WorkspaceId) -> Result<bool, OneError> {
        let tokens: &[&str] = if self.limits.is_some() {
            &["compute:manage", "compute:spend"]
        } else {
            &["compute:manage"]
        };
        if !granted(
            self.tenancy
                .authorize_each(actor, workspace, tokens)
                .await
                .and_then(ever_one_tenancy::Answers::all),
        )? {
            return Ok(false);
        }
        match actor {
            Principal::ApiKey { key, .. } => self.tenancy.key_usable(key).await,
            Principal::Account { session, .. } | Principal::WorkspaceSession { session, .. } => {
                self.tenancy.session_live(&session.to_string()).await
            }
            Principal::Assistant { .. } | Principal::Workflow { .. } => Ok(true),
            _ => Ok(false),
        }
    }

    // Do not wait for another connection from the same pool while holding the
    // journal lock. Revalidate the operation and its actor under that lock.
    async fn preflight(&self, due: &Due) -> Result<Option<Principal>, OneError> {
        if !self.enabled {
            return Ok(None);
        }
        let mut conn = self.pool.acquire().await.map_err(pg)?;
        let journal: Option<Value> = sqlx::query_scalar(
            "SELECT journal FROM p_compute.rental_simulations WHERE workspace_id=$1",
        )
        .bind(due.workspace.to_string())
        .fetch_optional(&mut *conn)
        .await
        .map_err(pg)?;
        let Some(journal) = journal else {
            return Ok(None);
        };
        let state: Simulation = serde_json::from_value(journal).map_err(OneError::internal)?;
        let Some((_, cutoff)) = state.reservation(&due.operation) else {
            return Ok(None);
        };
        if events::clock(&mut conn).await? >= cutoff {
            return Ok(None);
        }
        drop(conn);
        if let Some(actor) = state.dispatch_actor(&due.operation)
            && self.allowed(actor, due.workspace).await?
        {
            return Ok(Some(actor.clone()));
        }
        Ok(None)
    }

    async fn place(&self, due: Due) -> Result<(), OneError> {
        let actor = self.preflight(&due).await?;
        let workspace = due.workspace.to_string();
        let operation = &due.operation;
        let mut tx = self.pool.begin().await.map_err(pg)?;
        let mut state = locked(&mut tx, &workspace).await?;
        state.queued_delivery = self.enabled;
        state.agent_limits = self.limits;
        state.agent_approval = self.approval;
        let Some((resource, cutoff)) = state.reservation(operation) else {
            return tx.commit().await.map_err(pg);
        };
        if receipt(&mut tx, &workspace, operation).await?.is_some() {
            // Once placed, only the original receipt matters. Never start a
            // second interval, even if policy or permissions have since changed.
            let now = events::clock(&mut tx).await?;
            if now >= cutoff {
                reconcile(&mut tx, &workspace, &mut state, operation, now).await?;
            }
            return tx.commit().await.map_err(pg);
        }

        let mut allowed = actor.is_some() && actor.as_ref() == state.dispatch_actor(operation);
        if allowed
            && self.limits.is_some()
            && let Some(key @ Principal::ApiKey { .. }) = &actor
        {
            allowed = granted(
                self.tenancy
                    .recheck_key_scopes(
                        &self.pool,
                        &mut tx,
                        key,
                        due.workspace,
                        &["compute:manage", "compute:spend"],
                    )
                    .await,
            )?;
        }
        if allowed {
            funds::check(&mut tx, &workspace, &state, None).await?;
        }
        let now = events::clock(&mut tx).await?;
        if allowed && state.delivery_allowed(operation, now) {
            sqlx::query(
                "INSERT INTO p_compute.rental_placements (workspace_id,operation_id,resource_id,started_us)
                 VALUES ($1,$2,$3,$4)",
            ).bind(&workspace).bind(operation).bind(resource).bind(now)
                .execute(&mut *tx).await.map_err(pg)?;
            let payload = json!({"workspace":workspace,"operation":operation});
            enqueue_job(&mut tx, &JobSpec::now(CONFIRM, payload))
                .await
                .map_err(OneError::from)?;
        } else if state.fail_placement(operation, now) {
            funds::advance(&mut tx, &workspace, &state, operation).await?;
            events::save(&mut tx, &workspace, &state).await?;
        }
        tx.commit().await.map_err(pg)
    }
}

#[async_trait]
impl JobHandler for Place {
    fn kind(&self) -> &'static str {
        PLACE
    }

    async fn run(&self, payload: Value) -> JobOutcome {
        let Ok(due) = serde_json::from_value(payload) else {
            return JobOutcome::Park("invalid simulation placement job".into());
        };
        outcome(self.place(due).await)
    }
}

pub(crate) struct Confirm(pub(crate) PgPool);

impl Confirm {
    async fn confirm(&self, due: Due) -> Result<(), OneError> {
        let workspace = due.workspace.to_string();
        let mut tx = self.0.begin().await.map_err(pg)?;
        let mut state = locked(&mut tx, &workspace).await?;
        let now = events::clock(&mut tx).await?;
        reconcile(&mut tx, &workspace, &mut state, &due.operation, now).await?;
        tx.commit().await.map_err(pg)
    }
}

#[async_trait]
impl JobHandler for Confirm {
    fn kind(&self) -> &'static str {
        CONFIRM
    }

    async fn run(&self, payload: Value) -> JobOutcome {
        let Ok(due) = serde_json::from_value(payload) else {
            return JobOutcome::Park("invalid simulation confirmation job".into());
        };
        outcome(self.confirm(due).await)
    }
}
