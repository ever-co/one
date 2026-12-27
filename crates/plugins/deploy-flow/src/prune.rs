//! `deploy-flow.prune`, daily (spec 083 plan §2): flows still `detected` or `planned` after 7
//! days go, finished flows after 90 days, idempotency keys stop answering after 30 days, and no
//! sealed value waits longer than 24 hours. A flow its program left `applying` (a compensation
//! that failed, a hard deadline) ends `failed`, saying why.

use std::time::Duration;

use async_trait::async_trait;
use ever_one_core::{OneError, Principal, WorkspaceId};
use ever_one_plugin_api::{JobHandler, JobOutcome, Schedule};
use ever_one_programs::{ProgramId, Status};
use serde_json::{Value, json};

use crate::{Deps, store};

/// The job's kind.
pub(crate) const PRUNE: &str = "deploy-flow.prune";

/// Hours after which a flow still `applying` is checked against its program (the program's hard
/// deadline is 2 hours, so a flow this old has a program that ended or is gone).
pub(crate) const STALE_APPLYING_HOURS: i32 = 3;

/// The recurring job.
pub(crate) fn schedules() -> Vec<Schedule> {
    vec![Schedule {
        kind: PRUNE,
        every: Duration::from_hours(24),
        payload: json!({}),
    }]
}

/// The job.
pub(crate) struct Prune(pub(crate) Deps);

#[async_trait]
impl JobHandler for Prune {
    fn kind(&self) -> &'static str {
        PRUNE
    }

    async fn run(&self, _payload: Value) -> JobOutcome {
        let settled = match settle_stale(&self.0).await {
            Ok(n) => n,
            Err(e) => return JobOutcome::from(e),
        };
        match store::prune(&self.0.pool).await {
            Ok(pruned) => {
                tracing::debug!(?pruned, settled, "deploy-flow: pruned");
                JobOutcome::Done
            }
            Err(e) => JobOutcome::from(e),
        }
    }
}

/// Ends the flows whose program ended without finishing them as `failed`, with the program's
/// last error as the cause; how many.
///
/// # Errors
/// Storage failures.
pub(crate) async fn settle_stale(deps: &Deps) -> Result<u64, OneError> {
    let Some(starter) = deps.starter.as_ref() else {
        return Ok(0);
    };
    let mut conn = deps.pool.acquire().await.map_err(store::pg)?;
    let stale = store::stale_applying(&mut conn, STALE_APPLYING_HOURS).await?;
    let mut settled = 0;
    for (id, workspace, program) in stale {
        let Ok(workspace) = workspace.parse::<WorkspaceId>() else {
            continue;
        };
        let view = match program.as_deref().map(ProgramId::parse).transpose() {
            Ok(Some(program)) => starter.get(&mut conn, &program).await?,
            Ok(None) | Err(_) => None,
        };
        let cause = match &view {
            Some(v) if matches!(v.status, Status::Running | Status::Waiting) => continue,
            Some(v) => v
                .last_error
                .clone()
                .unwrap_or_else(|| "the create program ended without finishing the flow".into()),
            None => "the create program is gone".into(),
        };
        let diagnosis = json!({ "step": "undo", "cause": cause, "fix": null, "next": "retry" });
        let mut tx = deps.pool.begin().await.map_err(store::pg)?;
        if store::fail_stale(&mut tx, workspace, &id, &diagnosis).await? {
            store::publish(
                &mut tx,
                workspace,
                store::FAILED,
                store::event(&id, "failed"),
            )
            .await?;
            store::audit(
                &mut tx,
                &Principal::System,
                workspace,
                "deploy-flow.settle",
                &id,
                json!({ "cause": cause }),
            )
            .await?;
            settled += 1;
        }
        tx.commit().await.map_err(store::pg)?;
    }
    Ok(settled)
}
