//! Host tasks (spec 040 decision 27, A-H19-12): a command run on a workspace's own
//! server itself, outside every container, as `root` or the user the server's flag names.
//!
//! - **Only on a workspace's own server** (a target it owns: a platform server is no
//!   workspace's), **only while its `host_tasks` flag is on** (off by default), and only for a
//!   principal holding `jobs:host-tasks` (owners and admins; a custom role may). The flag and its
//!   user are set with `jobs.host_tasks.flag`, audited.
//! - **A host task is a job of its server** (`scope: host-task`), beside its built-in tasks
//!   ([`crate::server_tasks`]): `jobs.server_tasks.create` writes one (a command, or a script of at
//!   most 64 KiB run as `sh -c`, a timeout, a schedule or none), `.delete` removes it, and
//!   `.update`, `.trigger` and the minute pass treat it as every server task, with the flag and
//!   the permission checked again.
//! - **A run** is a one-off run of the `jobs.run` program with the contract's `host_as`: its
//!   deadline is the task's timeout, a cancel stops it, and its end moves the job's count and
//!   sends its job events. A target that does not claim `jobs_host_tasks` refuses it.

use ever_one_core::{Authorizer as _, OneError, WorkspaceId};
use ever_one_db::OutboxWriter;
use ever_one_deploy_api::workload_target::{
    MAX_HOST_COMMAND_BYTES, MAX_RUN_DEADLINE_S, Subject, is_host_user,
};
use ever_one_plugin_api::ActionContext;
use ever_one_plugin_api::actions::required_str;
use ever_one_programs::StartOptions;
use ever_one_schedule_api::{Cron, Zone};
use serde_json::{Value, json};

use crate::run::{Run, RunProgramState};
use crate::store::{self, pg};
use crate::{Deps, listing, server_tasks};

/// The permission every host task needs besides the action's own.
pub(crate) const HOST_TASKS: &str = "jobs:host-tasks";
/// The user a host task runs as unless the server's flag names another.
pub(crate) const RUN_AS: &str = "root";
/// A host task's timeout unless it names one: an hour.
const DEFAULT_TIMEOUT_S: u32 = 3_600;

/// The refusal of a host task while its server's flag is off.
pub(crate) fn off() -> OneError {
    OneError::invalid(
        "host tasks are off on this server: a workspace admin turns them on (`jobs.host_tasks.flag`)",
    )
}

/// `cx` holds [`HOST_TASKS`].
///
/// # Errors
/// Forbidden without it.
pub(crate) async fn require(deps: &Deps, cx: &ActionContext) -> Result<(), OneError> {
    deps.tenancy
        .authorize(&cx.principal, cx.workspace, HOST_TASKS)
        .await
}

/// `server`'s flag: whether host tasks are on, and the host user they run as.
///
/// # Errors
/// Storage failures.
pub(crate) async fn flag(deps: &Deps, server: &str) -> Result<(bool, String), OneError> {
    Ok(
        sqlx::query_as("SELECT enabled, run_as FROM p_jobs.host_task_flags WHERE server_id = $1")
            .bind(server)
            .fetch_optional(&deps.pool)
            .await
            .map_err(pg)?
            .unwrap_or_else(|| (false, RUN_AS.to_owned())),
    )
}

/// Records `cx`'s change in the audit log.
async fn audited(
    deps: &Deps,
    cx: &ActionContext,
    action: &str,
    target: &str,
    data: Value,
) -> Result<(), OneError> {
    let entry = ever_one_audit::Entry::new(&cx.principal, action)
        .target(target.to_owned())
        .data(data)
        .in_workspace(cx.workspace);
    let mut conn = deps.pool.acquire().await.map_err(pg)?;
    ever_one_audit::record(&mut conn, &entry)
        .await
        .map(|_| ())
        .map_err(OneError::from)
}

/// `jobs.host_tasks.flag`: turns `server`'s host tasks on or off, and names the host user they
/// run as (`root` unless named). Audited.
///
/// # Errors
/// A server not of this workspace; a user name that is not one; storage failures.
pub(crate) async fn set_flag(
    deps: &Deps,
    cx: &ActionContext,
    input: &Value,
) -> Result<Value, OneError> {
    let target =
        server_tasks::server_of(deps, cx.workspace, required_str(input, "server")?).await?;
    let enabled = input["enabled"].as_bool().unwrap_or(false);
    let run_as = input["run_as"].as_str().unwrap_or(RUN_AS);
    if !is_host_user(run_as) {
        return Err(OneError::invalid(format!(
            "`{run_as}` is not a user name of a host"
        )));
    }
    let by = cx
        .principal
        .account()
        .map_or_else(|| "a key".to_owned(), |a| a.to_string());
    sqlx::query(
        "INSERT INTO p_jobs.host_task_flags (server_id, enabled, run_as, changed_by, changed_at)
         VALUES ($1, $2, $3, $4, now())
         ON CONFLICT (server_id) DO UPDATE
            SET enabled = $2, run_as = $3, changed_by = $4, changed_at = now()",
    )
    .bind(&target.id)
    .bind(enabled)
    .bind(run_as)
    .bind(&by)
    .execute(&deps.pool)
    .await
    .map_err(pg)?;
    audited(
        deps,
        cx,
        "jobs.host_tasks.flag",
        &target.id,
        json!({ "enabled": enabled, "run_as": run_as }),
    )
    .await?;
    Ok(json!({ "server": target.id, "enabled": enabled, "run_as": run_as }))
}

/// Whether `name` may name a host task: a lower-case letter, then up to 40 lower-case letters,
/// digits or `-` (a built-in task's name has a dot, so none is taken).
fn valid_name(name: &str) -> bool {
    let mut chars = name.chars();
    chars.next().is_some_and(|c| c.is_ascii_lowercase())
        && name.len() <= 41
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

/// The command `input` asks for: its `command`, or its `script` as `sh -c`.
fn command_of(input: &Value) -> Result<Vec<String>, OneError> {
    let command: Vec<String> = match (input.get("command"), input["script"].as_str()) {
        (Some(c), None) => c
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default(),
        (None, Some(script)) => vec!["sh".into(), "-c".into(), script.to_owned()],
        _ => return Err(OneError::invalid("give `command` or `script`, not both")),
    };
    if command.first().is_none_or(String::is_empty) {
        return Err(OneError::invalid("a host task has a command"));
    }
    if command.iter().map(String::len).sum::<usize>() > MAX_HOST_COMMAND_BYTES {
        return Err(OneError::invalid(
            "a host task's command or script is at most 64 KiB",
        ));
    }
    Ok(command)
}

/// `jobs.server_tasks.create`: a host task of `server` (its flag on). Audited; answers the task.
///
/// # Errors
/// A server not of this workspace, its flag off, a name taken or not one, a command, timeout,
/// schedule or zone refused; storage failures.
pub(crate) async fn create(
    deps: &Deps,
    cx: &ActionContext,
    input: &Value,
) -> Result<Value, OneError> {
    let target =
        server_tasks::server_of(deps, cx.workspace, required_str(input, "server")?).await?;
    if !flag(deps, &target.id).await?.0 {
        return Err(off());
    }
    let name = required_str(input, "name")?;
    if !valid_name(name) {
        return Err(OneError::invalid(
            "a host task's name is a lower-case letter, then up to 40 lower-case letters, digits or `-`",
        ));
    }
    let command = command_of(input)?;
    let timeout_s = input["timeout_s"]
        .as_u64()
        .and_then(|t| u32::try_from(t).ok())
        .unwrap_or(DEFAULT_TIMEOUT_S);
    if timeout_s == 0 || timeout_s > MAX_RUN_DEADLINE_S {
        return Err(OneError::invalid(format!(
            "a host task's timeout is between 1 and {MAX_RUN_DEADLINE_S} seconds"
        )));
    }
    let schedule = input["schedule"].as_str();
    if let Some(s) = schedule {
        Cron::parse(s).map_err(|e| OneError::invalid(format!("schedule: {e}")))?;
    }
    let timezone = input["timezone"].as_str();
    if let Some(z) = timezone {
        Zone::parse(z).map_err(|e| OneError::invalid(format!("timezone: {e}")))?;
    }
    let id = format!("job_{}", ulid::Ulid::new().to_string().to_lowercase());
    let made = sqlx::query(
        "INSERT INTO p_jobs.jobs (id, workspace_id, resource_id, name, scope, server_id, target_id,
             schedule, timezone, command, active_deadline_s)
         VALUES ($1, $2, $3, $4, 'host-task', $3, $3, $5, $6, $7, $8)
         ON CONFLICT (resource_id, name) DO NOTHING",
    )
    .bind(&id)
    .bind(cx.workspace.to_string())
    .bind(&target.id)
    .bind(name)
    .bind(schedule)
    .bind(timezone)
    .bind(json!(command))
    .bind(i32::try_from(timeout_s).unwrap_or(i32::MAX))
    .execute(&deps.pool)
    .await
    .map_err(pg)?;
    if made.rows_affected() == 0 {
        return Err(OneError::Conflict(format!(
            "`{name}` is a task of this server already"
        )));
    }
    audited(
        deps,
        cx,
        "jobs.server_tasks.create",
        &id,
        json!({ "server": target.id, "name": name, "argc": command.len(),
                "schedule": schedule, "timeout_s": timeout_s }),
    )
    .await?;
    listing::get(deps, cx.workspace, &id, time::OffsetDateTime::now_utc()).await
}

/// `jobs.server_tasks.delete`: removes a host task of `server` (a built-in one cannot go).
/// Audited.
///
/// # Errors
/// A server or task not of this workspace, a built-in task; storage failures.
pub(crate) async fn delete(
    deps: &Deps,
    cx: &ActionContext,
    input: &Value,
) -> Result<Value, OneError> {
    let target =
        server_tasks::server_of(deps, cx.workspace, required_str(input, "server")?).await?;
    let name = required_str(input, "task")?;
    let row: Option<(String, String)> = sqlx::query_as(
        "SELECT id, scope FROM p_jobs.jobs
          WHERE resource_id = $1 AND name = $2 AND workspace_id = $3 AND deleted_at IS NULL",
    )
    .bind(&target.id)
    .bind(name)
    .bind(cx.workspace.to_string())
    .fetch_optional(&deps.pool)
    .await
    .map_err(pg)?;
    let (id, scope) = row.ok_or_else(|| OneError::not_found(format!("task {name}")))?;
    if scope != "host-task" {
        return Err(OneError::invalid(
            "a built-in task cannot be deleted: suspend it instead",
        ));
    }
    sqlx::query("UPDATE p_jobs.jobs SET deleted_at = now(), updated_at = now() WHERE id = $1")
        .bind(&id)
        .execute(&deps.pool)
        .await
        .map_err(pg)?;
    audited(
        deps,
        cx,
        "jobs.server_tasks.delete",
        &id,
        json!({ "server": target.id, "name": name }),
    )
    .await?;
    Ok(json!({ "id": id, "deleted": true }))
}

/// Starts a run of the host task `job` of `server` now (`trigger`: `schedule` or `manual`): a
/// run of the `jobs.run` program, as the host user the server's flag names. The caller has
/// checked the flag is on. Answers the run.
///
/// # Errors
/// No programs engine; storage failures.
pub(crate) async fn start(
    deps: &Deps,
    workspace: WorkspaceId,
    job: &str,
    server: &str,
    trigger: &str,
    requested_by: Option<&str>,
) -> Result<String, OneError> {
    let starter = deps
        .starter
        .as_ref()
        .ok_or_else(|| OneError::NotConfigured("the programs engine is not running".into()))?;
    let (command, deadline): (Value, i32) = sqlx::query_as(
        "SELECT command, active_deadline_s FROM p_jobs.jobs WHERE id = $1 AND workspace_id = $2",
    )
    .bind(job)
    .bind(workspace.to_string())
    .fetch_one(&deps.pool)
    .await
    .map_err(pg)?;
    let command: Vec<String> = command
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    let deadline_s = u32::try_from(deadline).unwrap_or(DEFAULT_TIMEOUT_S);
    let (_, run_as) = flag(deps, server).await?;
    let id = format!("jrn_{}", ulid::Ulid::new().to_string().to_lowercase());
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    store::insert(
        &mut tx,
        &store::NewRun {
            id: &id,
            workspace,
            project: None,
            environment: None,
            resource: server,
            trigger,
            request_key: None,
            process: None,
            command: &command,
            target: server,
            release: None,
            deadline_s,
            requested_by,
            job: Some(job),
        },
    )
    .await?;
    sqlx::query("UPDATE p_jobs.jobs SET last_run_id = $2, updated_at = now() WHERE id = $1")
        .bind(job)
        .bind(&id)
        .execute(&mut *tx)
        .await
        .map_err(pg)?;
    let program = starter
        .start::<Run>(
            &mut tx,
            Some(server),
            &RunProgramState {
                run: id.clone(),
                workspace,
                target: server.to_owned(),
                subject: Subject::new(workspace, "", "", server),
                process: String::new(),
                command,
                deadline_s,
                cpu_millis: 0,
                memory_mib: 0,
                target_ref: None,
                started_at: None,
                exec: false,
                job: Some(job.to_owned()),
                host_as: Some(run_as),
            },
            StartOptions {
                workspace: Some(workspace),
                created_by: requested_by.map(str::to_owned),
                on_conflict: None,
            },
        )
        .await?;
    store::set_program(&mut tx, &id, program.id.as_str()).await?;
    let fields = store::event(&mut tx, &id).await?;
    OutboxWriter::append(
        &mut tx,
        &ever_one_core::PendingEvent::new(store::topic(workspace), "job.run.queued", fields),
    )
    .await
    .map_err(OneError::from)?;
    tx.commit().await.map_err(pg)?;
    Ok(id)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, reason = "tests")]

    use serde_json::json;

    use super::{command_of, valid_name};

    #[test]
    fn a_host_task_has_a_name_a_command_or_a_script_of_at_most_64_kib() {
        assert!(valid_name("disk-report"));
        for bad in ["Disk", "1st", "engine.prune", "a b", ""] {
            assert!(!valid_name(bad), "{bad}");
        }
        assert_eq!(
            command_of(&json!({ "command": ["df", "-h"] })).unwrap(),
            ["df", "-h"]
        );
        assert_eq!(
            command_of(&json!({ "script": "df -h | tail -1" })).unwrap(),
            ["sh", "-c", "df -h | tail -1"]
        );
        assert!(command_of(&json!({ "command": ["df"], "script": "df" })).is_err());
        assert!(command_of(&json!({})).is_err());
        assert!(command_of(&json!({ "script": "x".repeat(64 * 1024) })).is_err());
    }
}
