//! Suspension (spec 040 / H19 decisions 24 and 28): a job One holds suspended fires
//! nothing on its target.
//!
//! - **By hand:** `jobs.suspend` and `jobs.resume` ([`crate::actions`]). A resumed job fires from
//!   its next occurrence (none passed while it was suspended runs) and keeps its failure count:
//!   its next success sends `job.recovered`, and a failure while the count is at its threshold
//!   suspends it again.
//! - **On its own:** a job whose `max_consecutive_failures` is above 0 is suspended when its
//!   count reaches it, with the reason `auto_disabled` and the event `job.disabled`
//!   ([`crate::outcome`]).
//! - **The target hears of it.** Each apply reads the resource's suspended jobs through the
//!   platform's `JobReports` slot ([`suspended`]). A change between two applies is told to the
//!   target at once, as the resource's whole set (`WorkloadTarget::suspend_jobs`, [`push`]), and
//!   `jobs.push`, every minute, tells it again while a job's `pushed_suspended` is not its
//!   `suspended`: a target unreachable then hears of it once it is back. A target that does not
//!   fire jobs itself (`Unsupported`) has nothing to be told.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError, Weak};

use async_trait::async_trait;
use ever_one_core::{OneError, WorkspaceId};
use ever_one_deploy_api::workload_target::{Subject, TargetCx, TargetError};
use ever_one_plugin_api::{ActionContext, CronSchedule, JobHandler, JobOutcome};
use serde_json::{Value, json};
use sqlx::Row as _;

use crate::Deps;
use crate::store::{self, pg};

/// The kind of the pass that tells targets what they were not told yet.
pub(crate) const KIND: &str = "jobs.push";

/// The most resources one pass tells.
const PER_PASS: i64 = 200;

/// Every minute.
pub(crate) fn schedule() -> CronSchedule {
    CronSchedule::new(KIND, "* * * * *", json!({}))
}

/// The names of `resource`'s suspended jobs, in name order.
///
/// # Errors
/// Storage failures.
pub(crate) async fn suspended(deps: &Deps, resource: &str) -> Result<Vec<String>, OneError> {
    sqlx::query_scalar(
        "SELECT name FROM p_jobs.jobs
          WHERE resource_id = $1 AND deleted_at IS NULL AND suspended ORDER BY name",
    )
    .bind(resource)
    .fetch_all(&deps.pool)
    .await
    .map_err(pg)
}

/// What telling a resource's target did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Telling {
    /// The target holds the set now.
    Told,
    /// Nothing to tell: no job, no target, or a target that does not fire jobs itself.
    Nothing,
    /// The target could not be told now; `jobs.push` tells it again.
    Later(String),
}

impl Telling {
    fn as_str(&self) -> &'static str {
        match self {
            Self::Told => "told",
            Self::Nothing => "nothing",
            Self::Later(_) => "later",
        }
    }
}

type DeliveryLock = tokio::sync::Mutex<()>;

/// Serialize deliveries within this plugin instance, including background suspensions and the
/// minute pass. The directory lock only protects the map, never a database or target call.
#[derive(Clone, Default)]
pub(crate) struct PushLocks(Arc<Mutex<BTreeMap<String, Weak<DeliveryLock>>>>);

impl PushLocks {
    fn for_resource(&self, resource: &str) -> Arc<DeliveryLock> {
        let mut locks = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(lock) = locks.get(resource).and_then(Weak::upgrade) {
            return lock;
        }
        locks.retain(|_, lock| lock.strong_count() > 0);
        let lock = Arc::new(tokio::sync::Mutex::new(()));
        locks.insert(resource.to_owned(), Arc::downgrade(&lock));
        lock
    }
}

/// Tells `resource`'s target which of its jobs are suspended, and records what it was told.
///
/// # Errors
/// Storage failures; the target directory's.
pub(crate) async fn push(deps: &Deps, resource: &str) -> Result<Telling, OneError> {
    // A resume can reach the target while an older background push is still recording its
    // acknowledgement. Order the read, delivery and acknowledgement together for this resource.
    let lock = deps.pushes.for_resource(resource);
    let _delivery = lock.lock().await;
    let rows = sqlx::query(
        "SELECT name, suspended, workspace_id, project_id, environment_id, target_id
           FROM p_jobs.jobs WHERE resource_id = $1 AND deleted_at IS NULL ORDER BY name",
    )
    .bind(resource)
    .fetch_all(&deps.pool)
    .await
    .map_err(pg)?;
    let Some(first) = rows.first() else {
        return Ok(Telling::Nothing);
    };
    let mut names = Vec::new();
    for row in &rows {
        if row.try_get::<bool, _>("suspended").map_err(pg)? {
            names.push(row.try_get::<String, _>("name").map_err(pg)?);
        }
    }
    let target: Option<String> = first.try_get("target_id").map_err(pg)?;
    let workspace: Option<WorkspaceId> = first
        .try_get::<String, _>("workspace_id")
        .map_err(pg)?
        .parse()
        .ok();
    let told = match (target, workspace) {
        (Some(target), Some(workspace)) => match deps.directory.resolve(&target).await? {
            None => Telling::Nothing,
            Some(row) => match deps.targets.get(row.kind) {
                None => Telling::Nothing,
                Some(adapter) => {
                    let subject = Subject::new(
                        workspace,
                        first
                            .try_get::<Option<String>, _>("project_id")
                            .map_err(pg)?
                            .unwrap_or_default(),
                        first
                            .try_get::<Option<String>, _>("environment_id")
                            .map_err(pg)?
                            .unwrap_or_default(),
                        resource,
                    );
                    match adapter
                        .suspend_jobs(&TargetCx::new(), &row, &subject, &names)
                        .await
                    {
                        Ok(()) => Telling::Told,
                        Err(TargetError::Unreachable(why) | TargetError::Transient(why)) => {
                            Telling::Later(why)
                        }
                        Err(TargetError::Unsupported(_)) => Telling::Nothing,
                        Err(other) => {
                            tracing::warn!(resource, error = %other, "jobs: a target refused the suspended jobs");
                            Telling::Nothing
                        }
                    }
                }
            },
        },
        _ => Telling::Nothing,
    };
    if !matches!(told, Telling::Later(_)) {
        sqlx::query(
            "UPDATE p_jobs.jobs SET pushed_suspended = (name = ANY($2))
              WHERE resource_id = $1 AND deleted_at IS NULL",
        )
        .bind(resource)
        .bind(&names)
        .execute(&deps.pool)
        .await
        .map_err(pg)?;
    }
    Ok(told)
}

/// Tells `resource`'s target in the background (after a job was suspended on its own); what
/// fails is told again by `jobs.push`.
pub(crate) fn push_later(deps: &Deps, resource: String) {
    let deps = deps.clone();
    tokio::spawn(async move {
        if let Err(e) = push(&deps, &resource).await {
            tracing::warn!(resource, error = %e, "jobs: the suspended jobs were not told");
        }
    });
}

/// One `jobs.push` pass: how many resources' targets were told.
///
/// # Errors
/// Storage failures.
pub(crate) async fn pass(deps: &Deps) -> Result<usize, OneError> {
    let resources: Vec<String> = sqlx::query_scalar(
        "SELECT DISTINCT resource_id FROM p_jobs.jobs
          WHERE deleted_at IS NULL AND suspended <> pushed_suspended
            AND scope NOT IN ('server-task', 'host-task')
          ORDER BY resource_id LIMIT $1",
    )
    .bind(PER_PASS)
    .fetch_all(&deps.pool)
    .await
    .map_err(pg)?;
    let mut told = 0;
    for resource in resources {
        match push(deps, &resource).await? {
            Telling::Later(why) => {
                tracing::debug!(resource, why, "jobs.push: the target is told later");
            }
            Telling::Told | Telling::Nothing => told += 1,
        }
    }
    Ok(told)
}

/// The `jobs.push` handler.
pub(crate) struct Push(pub(crate) Deps);

#[async_trait]
impl JobHandler for Push {
    fn kind(&self) -> &'static str {
        KIND
    }

    async fn run(&self, _payload: Value) -> JobOutcome {
        match pass(&self.0).await {
            Ok(_) => JobOutcome::Done,
            Err(e) => e.into(),
        }
    }
}

/// The job a `jobs.suspend` or `jobs.resume` names: by its id, or by its resource and name.
pub(crate) async fn named(
    deps: &Deps,
    cx: &ActionContext,
    input: &Value,
) -> Result<String, OneError> {
    let row: Option<String> = match (
        input["job"].as_str(),
        input["resource"].as_str(),
        input["name"].as_str(),
    ) {
        (Some(job), None, None) => sqlx::query_scalar(
            "SELECT id FROM p_jobs.jobs WHERE id = $1 AND workspace_id = $2 AND deleted_at IS NULL",
        )
        .bind(job)
        .bind(cx.workspace.to_string())
        .fetch_optional(&deps.pool)
        .await
        .map_err(pg)?,
        (None, Some(resource), Some(name)) => sqlx::query_scalar(
            "SELECT id FROM p_jobs.jobs
              WHERE resource_id = $1 AND name = $2 AND workspace_id = $3 AND deleted_at IS NULL",
        )
        .bind(resource)
        .bind(name)
        .bind(cx.workspace.to_string())
        .fetch_optional(&deps.pool)
        .await
        .map_err(pg)?,
        _ => {
            return Err(OneError::invalid(
                "name the job by `job`, or by `resource` and `name`",
            ));
        }
    };
    row.ok_or_else(|| OneError::not_found("job"))
}

/// Suspends (`suspend`) or resumes the job `input` names, tells its target, and answers the job.
///
/// # Errors
/// Invalid input; a job not of this workspace; storage failures.
pub(crate) async fn set(
    deps: &Deps,
    cx: &ActionContext,
    input: &Value,
    suspend: bool,
) -> Result<Value, OneError> {
    let id = named(deps, cx, input).await?;
    let resource: String = sqlx::query_scalar(
        "UPDATE p_jobs.jobs SET suspended = $2,
                suspend_reason = CASE WHEN $2 THEN COALESCE(suspend_reason, 'manual') END,
                suspended_at = CASE WHEN $2 THEN COALESCE(suspended_at, now()) END,
                updated_at = now()
          WHERE id = $1
          RETURNING resource_id",
    )
    .bind(&id)
    .bind(suspend)
    .fetch_one(&deps.pool)
    .await
    .map_err(pg)?;
    let told = push(deps, &resource).await?;
    let mut job = view(deps, &id).await?;
    job["target"] = json!(told.as_str());
    Ok(job)
}

/// A job's row as the actions answer it.
///
/// # Errors
/// Storage failures; a job that is not there.
pub(crate) async fn view(deps: &Deps, id: &str) -> Result<Value, OneError> {
    let row = sqlx::query(
        "SELECT id, resource_id, name, schedule, timezone, suspended, suspend_reason,
                suspended_at, consecutive_failures, failing_since, max_consecutive_failures
           FROM p_jobs.jobs WHERE id = $1",
    )
    .bind(id)
    .fetch_optional(&deps.pool)
    .await
    .map_err(pg)?
    .ok_or_else(|| OneError::not_found(format!("job {id}")))?;
    Ok(json!({
        "id": row.try_get::<String, _>("id").map_err(pg)?,
        "resource_id": row.try_get::<String, _>("resource_id").map_err(pg)?,
        "name": row.try_get::<String, _>("name").map_err(pg)?,
        "schedule": row.try_get::<Option<String>, _>("schedule").map_err(pg)?,
        "timezone": row.try_get::<Option<String>, _>("timezone").map_err(pg)?,
        "suspended": row.try_get::<bool, _>("suspended").map_err(pg)?,
        "suspend_reason": row.try_get::<Option<String>, _>("suspend_reason").map_err(pg)?,
        "suspended_at": store::ts(row.try_get("suspended_at").map_err(pg)?),
        "consecutive_failures": row.try_get::<i32, _>("consecutive_failures").map_err(pg)?,
        "failing_since": store::ts(row.try_get("failing_since").map_err(pg)?),
        "max_consecutive_failures":
            row.try_get::<i32, _>("max_consecutive_failures").map_err(pg)?,
    }))
}

#[cfg(test)]
mod tests {
    use super::{PushLocks, Telling};

    #[test]
    fn a_resume_waits_for_the_previous_push_of_that_resource_only() {
        let pushes = PushLocks::default();
        let background = pushes.for_resource("shop");
        let held = background.try_lock();
        assert!(held.is_ok());
        let resume = pushes.clone().for_resource("shop");
        assert!(resume.try_lock().is_err());
        assert!(pushes.for_resource("other").try_lock().is_ok());
        drop(held);
        assert!(resume.try_lock().is_ok());
    }

    #[test]
    fn what_telling_a_target_did_reads_as_one_word() {
        assert_eq!(Telling::Told.as_str(), "told");
        assert_eq!(Telling::Nothing.as_str(), "nothing");
        assert_eq!(Telling::Later("offline".into()).as_str(), "later");
    }
}
