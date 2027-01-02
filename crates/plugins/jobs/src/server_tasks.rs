//! A server's built-in maintenance tasks (spec 040 decision 26, A-H19-13): each a job
//! of the server (`scope: server-task`, its `resource_id` the server's target) with a schedule a
//! person may change, a history of runs, "run now" and the job events of every job.
//!
//! - **The rows** are made when the server's agent links (`compute.node_linked`, the
//!   [`ServersConsumer`]) and whenever its tasks are listed: one per [`ServerTask`], with its
//!   default schedule (UTC: One knows no server's zone yet).
//! - **The schedule** is One's: [`KIND`] (each minute) fires each task whose next occurrence has
//!   come, once per occurrence (its run key), then reads its next. A suspended task fires
//!   nothing. A server that was down fires one run for the occurrences it missed.
//! - **A run** is a run row of the job (`running`), the target's answer
//!   ([`ever_one_deploy_api::workload_target::WorkloadTarget::server_task`]), and the row ended
//!   with its job's failure count moved and its job events, as every job's ([`crate::outcome`]).

use async_trait::async_trait;
use ever_one_core::{Event, OneError, WorkspaceId};
use ever_one_db::OutboxWriter;
use ever_one_deploy_api::workload_target::{
    IdempotencyKey, ServerTask, TargetCx, TargetError, TargetRow,
};
use ever_one_plugin_api::{ActionContext, CronSchedule, EventConsumer, JobHandler, JobOutcome};
use ever_one_schedule_api::{Cron, Zone};
use serde_json::{Value, json};
use sqlx::Row as _;
use time::OffsetDateTime;

use crate::store::{self, pg};
use crate::{Deps, listing, outcome};

/// The job that fires the tasks whose time has come.
pub(crate) const KIND: &str = "jobs.server_tasks";
/// The consumer that makes a linked server's task rows.
pub(crate) const CONSUMER: &str = "jobs.servers";
/// The compute plugin's event when a server's agent links.
const NODE_LINKED: &str = "compute.node_linked";
/// How long a task may take, in seconds (a run row's deadline).
const DEADLINE_S: i32 = 3_600;
/// The most tasks one pass fires.
const PER_PASS: i64 = 200;

/// Each minute.
pub(crate) fn schedule() -> CronSchedule {
    CronSchedule::new(KIND, "* * * * *", json!({}))
}

/// The server `server` of `workspace`, named by its target (`tgt_…`) or by itself (`srv_…`, as
/// its page in the console knows it): a target the workspace owns, or not found.
pub(crate) async fn server_of(
    deps: &Deps,
    workspace: WorkspaceId,
    server: &str,
) -> Result<TargetRow, OneError> {
    let row = if server.starts_with("srv_") {
        deps.directory.of_server(server).await?
    } else {
        deps.directory.resolve(server).await?
    };
    row.filter(|row| row.workspace == Some(workspace))
        .ok_or_else(|| OneError::not_found(format!("server {server}")))
}

/// Makes `server`'s built-in task rows (a row that exists is left as it is).
///
/// # Errors
/// Storage failures.
pub(crate) async fn ensure(
    deps: &Deps,
    workspace: WorkspaceId,
    server: &str,
) -> Result<(), OneError> {
    for task in ServerTask::ALL {
        sqlx::query(
            "INSERT INTO p_jobs.jobs (id, workspace_id, resource_id, name, scope, server_id,
                 target_id, schedule, command, active_deadline_s)
             VALUES ($1, $2, $3, $4, 'server-task', $3, $3, $5, $6, $7)
             ON CONFLICT (resource_id, name) DO NOTHING",
        )
        .bind(format!(
            "job_{}",
            ulid::Ulid::new().to_string().to_lowercase()
        ))
        .bind(workspace.to_string())
        .bind(server)
        .bind(task.as_str())
        .bind(task.default_schedule())
        .bind(json!([task.as_str()]))
        .bind(DEADLINE_S)
        .execute(&deps.pool)
        .await
        .map_err(pg)?;
    }
    Ok(())
}

/// A task's row as a run needs it.
struct TaskRow {
    id: String,
    workspace: WorkspaceId,
    server: String,
    /// The built-in task, or none for a host task (decision 27).
    task: Option<ServerTask>,
}

/// `server`'s task `task` of `workspace`.
async fn task_row(
    deps: &Deps,
    workspace: WorkspaceId,
    server: &str,
    task: &str,
) -> Result<TaskRow, OneError> {
    let (id, scope): (String, String) = sqlx::query_as(
        "SELECT id, scope FROM p_jobs.jobs
          WHERE resource_id = $1 AND name = $2 AND workspace_id = $3
            AND scope IN ('server-task', 'host-task') AND deleted_at IS NULL",
    )
    .bind(server)
    .bind(task)
    .bind(workspace.to_string())
    .fetch_optional(&deps.pool)
    .await
    .map_err(pg)?
    .ok_or_else(|| OneError::not_found(format!("task {task} of {server}")))?;
    Ok(TaskRow {
        id,
        workspace,
        server: server.to_owned(),
        task: if scope == "server-task" {
            ServerTask::parse(task)
        } else {
            None
        },
    })
}

/// How a run of a task ended: `(status, reason, exit code, tail)`.
fn ended_as(
    answer: Result<ever_one_deploy_api::workload_target::ServerTaskOutcome, TargetError>,
) -> (&'static str, &'static str, Option<i32>, String) {
    match answer {
        Ok(o) if o.skipped => ("skipped", "skipped", None, o.summary),
        Ok(o) => {
            let text = match o.tail {
                Some(tail) => format!("{}\n{tail}", o.summary),
                None => o.summary,
            };
            if o.succeeded {
                ("succeeded", "completed", Some(0), text)
            } else {
                ("failed", "failed", Some(1), text)
            }
        }
        Err(TargetError::Unsupported(_)) => (
            "failed",
            "start_error",
            None,
            "this server does not run its tasks (its agent is older than spec 040's)".into(),
        ),
        Err(e) => ("failed", "start_error", None, e.to_string()),
    }
}

/// Runs `row`'s task now (`trigger`: `schedule` or `manual`), once per `occurrence` when it is
/// one: the run row, the target's answer, the row ended with its job events. Answers the run.
///
/// # Errors
/// Storage failures, and a target the server is no more.
async fn fire(
    deps: &Deps,
    row: &TaskRow,
    trigger: &str,
    occurrence: Option<OffsetDateTime>,
) -> Result<String, OneError> {
    let Some(task) = row.task else {
        return crate::host_tasks::start(deps, row.workspace, &row.id, &row.server, trigger, None)
            .await;
    };
    let run = format!("jrn_{}", ulid::Ulid::new().to_string().to_lowercase());
    let key = occurrence.map_or_else(|| run.clone(), |at| ever_one_schedule_api::key(&row.id, at));
    let made = sqlx::query(
        "INSERT INTO p_jobs.runs (id, job_id, workspace_id, resource_id, kind, trigger, occurrence,
             run_key, command, status, target_id, deadline_s, started_at)
         VALUES ($1, $2, $3, $4, 'user', $5, $6, $7, $8, 'running', $4, $9, now())
         ON CONFLICT (run_key) DO NOTHING",
    )
    .bind(&run)
    .bind(&row.id)
    .bind(row.workspace.to_string())
    .bind(&row.server)
    .bind(trigger)
    .bind(occurrence)
    .bind(&key)
    .bind(json!([task.as_str()]))
    .bind(DEADLINE_S)
    .execute(&deps.pool)
    .await
    .map_err(pg)?;
    if made.rows_affected() == 0 {
        // This occurrence was fired already (another worker, or a pass that ran out of time).
        return sqlx::query_scalar("SELECT id FROM p_jobs.runs WHERE run_key = $1")
            .bind(&key)
            .fetch_one(&deps.pool)
            .await
            .map_err(pg);
    }
    sqlx::query("UPDATE p_jobs.jobs SET last_run_id = $2, updated_at = now() WHERE id = $1")
        .bind(&row.id)
        .bind(&run)
        .execute(&deps.pool)
        .await
        .map_err(pg)?;
    let answer = match deps.directory.resolve(&row.server).await? {
        Some(target) => match deps.targets.get(target.kind) {
            Some(adapter) => {
                adapter
                    .server_task(
                        &TargetCx::new(),
                        &target,
                        task,
                        IdempotencyKey::derived(&key),
                    )
                    .await
            }
            None => Err(TargetError::unsupported("server_task")),
        },
        None => Err(TargetError::Invalid("the server is gone".into())),
    };
    let (status, reason, exit_code, text) = ended_as(answer);
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    sqlx::query(
        "UPDATE p_jobs.runs SET status = $2, reason = $3, exit_code = $4, tail = $5,
                ended_at = now()
          WHERE id = $1",
    )
    .bind(&run)
    .bind(status)
    .bind(reason)
    .bind(exit_code)
    .bind(store::last_bytes(&text))
    .execute(&mut *tx)
    .await
    .map_err(pg)?;
    let fields = store::event(&mut tx, &run).await?;
    OutboxWriter::append(
        &mut tx,
        &ever_one_core::PendingEvent::new(store::topic(row.workspace), "job.run.ended", fields),
    )
    .await
    .map_err(OneError::from)?;
    for event in outcome::ended(&mut tx, &run).await? {
        OutboxWriter::append(&mut tx, &event)
            .await
            .map_err(OneError::from)?;
    }
    tx.commit().await.map_err(pg)?;
    Ok(run)
}

/// Fires each task whose next occurrence has come, and reads the next of each that has none.
/// Answers how many it fired.
///
/// # Errors
/// Storage failures.
pub(crate) async fn pass(deps: &Deps, now: OffsetDateTime) -> Result<usize, OneError> {
    let rows = sqlx::query(
        "SELECT id, workspace_id, resource_id, name, scope, schedule, timezone, next_occurrence
           FROM p_jobs.jobs
          WHERE scope IN ('server-task', 'host-task') AND deleted_at IS NULL AND NOT suspended
            AND schedule IS NOT NULL AND (next_occurrence IS NULL OR next_occurrence <= $1)
          ORDER BY next_occurrence NULLS FIRST LIMIT $2",
    )
    .bind(now)
    .bind(PER_PASS)
    .fetch_all(&deps.pool)
    .await
    .map_err(pg)?;
    let mut fired = 0;
    for r in rows {
        let id: String = r.try_get("id").map_err(pg)?;
        let schedule: String = r.try_get("schedule").map_err(pg)?;
        let zone = r
            .try_get::<Option<String>, _>("timezone")
            .map_err(pg)?
            .and_then(|z| Zone::parse(&z).ok())
            .unwrap_or(Zone::UTC);
        let due: Option<OffsetDateTime> = r.try_get("next_occurrence").map_err(pg)?;
        let next = Cron::parse(&schedule)
            .ok()
            .and_then(|cron| cron.next_after(now, zone));
        // Claimed by moving it on: of two workers, one fires.
        let claimed = sqlx::query(
            "UPDATE p_jobs.jobs SET next_occurrence = $3
              WHERE id = $1 AND next_occurrence IS NOT DISTINCT FROM $2",
        )
        .bind(&id)
        .bind(due)
        .bind(next)
        .execute(&deps.pool)
        .await
        .map_err(pg)?;
        let (Some(due), 1) = (due, claimed.rows_affected()) else {
            continue;
        };
        let workspace: WorkspaceId = r
            .try_get::<String, _>("workspace_id")
            .map_err(pg)?
            .parse()
            .map_err(|_| OneError::invalid("a task's workspace"))?;
        let name: String = r.try_get("name").map_err(pg)?;
        let scope: String = r.try_get("scope").map_err(pg)?;
        let server: String = r.try_get("resource_id").map_err(pg)?;
        let task = ServerTask::parse(&name);
        if scope == "server-task" && task.is_none() {
            continue;
        }
        // A host task fires only while its server's flag is on (decision 27).
        if scope == "host-task" && !crate::host_tasks::flag(deps, &server).await?.0 {
            continue;
        }
        let row = TaskRow {
            id,
            workspace,
            server,
            task: if scope == "server-task" { task } else { None },
        };
        fire(deps, &row, "schedule", Some(due)).await?;
        fired += 1;
    }
    Ok(fired)
}

/// [`KIND`]'s handler.
pub(crate) struct Tick(pub(crate) Deps);

#[async_trait]
impl JobHandler for Tick {
    fn kind(&self) -> &'static str {
        KIND
    }

    async fn run(&self, _payload: Value) -> JobOutcome {
        match pass(&self.0, OffsetDateTime::now_utc()).await {
            Ok(_) => JobOutcome::Done,
            Err(e) => e.into(),
        }
    }
}

/// [`CONSUMER`]: a linked server of a workspace gets its task rows.
pub(crate) struct ServersConsumer(pub(crate) Deps);

#[async_trait]
impl EventConsumer for ServersConsumer {
    fn name(&self) -> &'static str {
        CONSUMER
    }

    fn wants(&self, event_type: &str) -> bool {
        event_type == NODE_LINKED
    }

    async fn handle(&self, event: &Event) -> Result<(), OneError> {
        // A platform server (no owner) is not a workspace's: its tasks are the platform's.
        let (Some(target), Some(workspace)) = (
            event.data.get("target").and_then(Value::as_str),
            event
                .data
                .get("workspace")
                .and_then(Value::as_str)
                .and_then(|w| w.parse::<WorkspaceId>().ok()),
        ) else {
            return Ok(());
        };
        ensure(&self.0, workspace, target).await
    }
}

/// `jobs.server_tasks.list`: `server`'s tasks, made when they are not yet, and whether its host
/// tasks are on and as which host user they run.
///
/// # Errors
/// A server not of this workspace; storage failures.
pub(crate) async fn list(
    deps: &Deps,
    cx: &ActionContext,
    input: &Value,
) -> Result<Value, OneError> {
    let server = ever_one_plugin_api::actions::required_str(input, "server")?;
    let target = server_of(deps, cx.workspace, server).await?;
    ensure(deps, cx.workspace, &target.id).await?;
    let mut out = listing::list(deps, cx.workspace, Some(&target.id), None, None, 100).await?;
    let (enabled, run_as) = crate::host_tasks::flag(deps, &target.id).await?;
    out["host_tasks"] = json!({ "enabled": enabled, "run_as": run_as });
    out["server"] = json!(target.id);
    Ok(out)
}

/// `jobs.server_tasks.update`: a task's `schedule`, `timezone` or `suspended`; answers the task.
///
/// # Errors
/// A server or task not of this workspace, a schedule or zone the schedule contract refuses;
/// storage failures.
pub(crate) async fn update(
    deps: &Deps,
    cx: &ActionContext,
    input: &Value,
) -> Result<Value, OneError> {
    use ever_one_plugin_api::actions::required_str;
    let server = required_str(input, "server")?;
    let target = server_of(deps, cx.workspace, server).await?;
    ensure(deps, cx.workspace, &target.id).await?;
    let row = task_row(deps, cx.workspace, &target.id, required_str(input, "task")?).await?;
    if row.task.is_none() {
        crate::host_tasks::require(deps, cx).await?;
    }
    let schedule = input["schedule"].as_str();
    if let Some(schedule) = schedule {
        Cron::parse(schedule).map_err(|e| OneError::invalid(format!("schedule: {e}")))?;
    }
    let timezone = input["timezone"].as_str();
    if let Some(zone) = timezone {
        Zone::parse(zone).map_err(|e| OneError::invalid(format!("timezone: {e}")))?;
    }
    sqlx::query(
        "UPDATE p_jobs.jobs
            SET schedule = COALESCE($2, schedule),
                timezone = CASE WHEN $3::bool THEN $4 ELSE timezone END,
                suspended = COALESCE($5, suspended),
                suspend_reason = CASE WHEN $5 IS NULL THEN suspend_reason
                                      WHEN $5 THEN COALESCE(suspend_reason, 'manual')
                                      ELSE NULL END,
                suspended_at = CASE WHEN $5 IS NULL THEN suspended_at
                                    WHEN $5 THEN COALESCE(suspended_at, now())
                                    ELSE NULL END,
                next_occurrence = NULL, updated_at = now()
          WHERE id = $1",
    )
    .bind(&row.id)
    .bind(schedule)
    .bind(input.get("timezone").is_some())
    .bind(timezone)
    .bind(input["suspended"].as_bool())
    .execute(&deps.pool)
    .await
    .map_err(pg)?;
    let entry = ever_one_audit::Entry::new(&cx.principal, "jobs.server_tasks.update")
        .target(row.id.clone())
        .data(
            json!({ "server": target.id, "task": required_str(input, "task")?,
                      "schedule": schedule, "timezone": timezone,
                      "suspended": input["suspended"] }),
        )
        .in_workspace(cx.workspace);
    let mut conn = deps.pool.acquire().await.map_err(pg)?;
    ever_one_audit::record(&mut conn, &entry)
        .await
        .map_err(OneError::from)?;
    drop(conn);
    listing::get(deps, cx.workspace, &row.id, OffsetDateTime::now_utc()).await
}

/// `jobs.server_tasks.trigger`: runs a task now and answers its run.
///
/// # Errors
/// A server or task not of this workspace; storage failures.
pub(crate) async fn trigger(
    deps: &Deps,
    cx: &ActionContext,
    input: &Value,
) -> Result<Value, OneError> {
    use ever_one_plugin_api::actions::required_str;
    let server = required_str(input, "server")?;
    let target = server_of(deps, cx.workspace, server).await?;
    ensure(deps, cx.workspace, &target.id).await?;
    let name = required_str(input, "task")?;
    let row = task_row(deps, cx.workspace, &target.id, name).await?;
    if row.task.is_none() {
        crate::host_tasks::require(deps, cx).await?;
        if !crate::host_tasks::flag(deps, &target.id).await?.0 {
            return Err(crate::host_tasks::off());
        }
    }
    let run = fire(deps, &row, "manual", None).await?;
    let entry = ever_one_audit::Entry::new(&cx.principal, "jobs.server_tasks.trigger")
        .target(run.clone())
        .data(json!({ "server": target.id, "task": name }))
        .in_workspace(cx.workspace);
    let mut conn = deps.pool.acquire().await.map_err(pg)?;
    ever_one_audit::record(&mut conn, &entry)
        .await
        .map_err(OneError::from)?;
    drop(conn);
    store::get(&deps.pool, cx.workspace, &run).await
}

/// The default schedules parse (the contract cannot check them: the schedule contract sits on
/// its tier).
#[cfg(test)]
mod tests {
    use ever_one_deploy_api::workload_target::{ServerTask, ServerTaskOutcome, TargetError};

    use super::ended_as;

    #[test]
    fn each_default_schedule_is_a_schedule() {
        for task in ServerTask::ALL {
            assert!(
                ever_one_schedule_api::Cron::parse(task.default_schedule()).is_ok(),
                "{task:?}"
            );
        }
    }

    #[test]
    fn a_tasks_answer_ends_its_run() {
        let ok = ServerTaskOutcome {
            succeeded: true,
            skipped: false,
            summary: "removed 2 images".into(),
            tail: Some("a\nb".into()),
        };
        assert_eq!(
            ended_as(Ok(ok)),
            (
                "succeeded",
                "completed",
                Some(0),
                "removed 2 images\na\nb".into()
            )
        );
        let skipped = ServerTaskOutcome {
            skipped: true,
            summary: "this server has no `apt`".into(),
            ..ServerTaskOutcome::default()
        };
        assert_eq!(ended_as(Ok(skipped)).0, "skipped");
        let failed = ServerTaskOutcome {
            summary: "the engine does not answer".into(),
            ..ServerTaskOutcome::default()
        };
        assert_eq!(ended_as(Ok(failed)).1, "failed");
        assert_eq!(
            ended_as(Err(TargetError::unsupported("server_task"))).1,
            "start_error"
        );
        assert_eq!(
            ended_as(Err(TargetError::Unreachable("down".into()))).0,
            "failed"
        );
    }
}
