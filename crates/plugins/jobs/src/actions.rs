//! The plugin's actions (spec 040 decision 28): the assistant's tools, `/v1/actions`, MCP, and the
//! routes under `/v1/jobs`. The permission is checked and the input validated against the schema
//! before a body runs.

use std::sync::Arc;

use async_trait::async_trait;
use ever_one_core::{Authorizer as _, OneError};
use ever_one_db::OutboxWriter;
use ever_one_deploy_api::workload_target::{DEFAULT_RUN_DEADLINE_S, MAX_RUN_DEADLINE_S, Subject};
use ever_one_plugin_api::actions::required_str;
use ever_one_plugin_api::{Action, ActionContext};
use ever_one_programs::StartOptions;
use serde_json::{Value, json};

use crate::Deps;
use crate::run::{Run, RunProgramState};
use crate::{host_tasks, listing, server_tasks, store, suspend};

macro_rules! action {
    ($ty:ident, $name:literal, $desc:literal, $perm:literal, $schema:expr, |$deps:ident, $cx:ident, $input:ident| $body:expr) => {
        pub(crate) struct $ty(pub(crate) Option<Deps>);

        #[async_trait]
        impl Action for $ty {
            fn name(&self) -> &'static str {
                $name
            }
            fn description(&self) -> &'static str {
                $desc
            }
            fn input_schema(&self) -> Value {
                $schema
            }
            fn permission(&self) -> &'static str {
                $perm
            }
            async fn run(&self, $cx: &ActionContext, $input: Value) -> Result<Value, OneError> {
                let $deps = self.0.as_ref().ok_or_else(|| {
                    OneError::NotConfigured("the jobs plugin is not started".into())
                })?;
                $body
            }
        }
    };
}

fn id_prop(what: &str) -> Value {
    json!({ "type": "string", "minLength": 1, "maxLength": 64, "description": what })
}

action!(
    RunCommand,
    "jobs.run",
    "Run a command once in a resource's current release: its image, variables, secrets and volumes, on the target it runs on. The run ends with the command's exit code and keeps the last lines of its output; it never restarts. In a protected environment (production by default) it also needs `jobs:run-protected`.",
    "jobs:run",
    json!({ "type": "object", "properties": {
        "resource": id_prop("A resource id (res_…)."),
        "process": { "type": "string", "minLength": 1, "maxLength": 63,
                     "description": "The process whose image and configuration the run uses (default: the workload's first, or the one named after the resource)." },
        "command": { "type": "array", "minItems": 1, "maxItems": 256,
                     "items": { "type": "string", "maxLength": 8192 },
                     "description": "The command and its arguments." },
        "timeout_s": { "type": "integer", "minimum": 1, "maximum": MAX_RUN_DEADLINE_S,
                       "description": "How long it may take (an hour by default)." },
        "cpu_millis": { "type": "integer", "minimum": 0, "maximum": 1_000_000 },
        "memory_mib": { "type": "integer", "minimum": 0, "maximum": 1_048_576 },
        "key": { "type": "string", "minLength": 1, "maxLength": 128,
                 "description": "An idempotency key: the same key starts one run." },
        "mode": { "type": "string", "enum": ["container", "exec"],
                  "description": "`container` (the default): a container of its own. `exec`: inside a ready replica of the process, sharing its files, memory and limits, on a target that runs commands there; it fails to start when no replica is ready." }
    }, "required": ["resource", "command"], "additionalProperties": false }),
    |deps, cx, input| start(deps, cx, &input).await
);

action!(
    GetRun,
    "jobs.runs.get",
    "Show one run of this workspace: its command, where it ran, its status, exit code and the last lines of its output.",
    "jobs:read",
    json!({ "type": "object", "properties": { "run": id_prop("A run id (jrn_…).") },
            "required": ["run"], "additionalProperties": false }),
    |deps, cx, input| store::get(&deps.pool, cx.workspace, required_str(&input, "run")?).await
);

action!(
    ListRuns,
    "jobs.runs.list",
    "List this workspace's runs, newest first (of one resource when named).",
    "jobs:read",
    json!({ "type": "object", "properties": {
        "resource": id_prop("A resource id (res_…)."),
        "job": id_prop("A job id (job_…): only its runs."),
        "before": id_prop("A run id: list the runs started before it."),
        "limit": { "type": "integer", "minimum": 1, "maximum": 100 }
    }, "additionalProperties": false }),
    |deps, cx, input| {
        let limit = input["limit"].as_i64().unwrap_or(25);
        let runs = store::list(
            &deps.pool,
            cx.workspace,
            store::Of {
                resource: input["resource"].as_str(),
                job: input["job"].as_str(),
            },
            input["before"].as_str(),
            limit,
        )
        .await?;
        let next = (i64::try_from(runs.len()).unwrap_or(i64::MAX) == limit)
            .then(|| {
                runs.last()
                    .and_then(|r| r["id"].as_str())
                    .map(str::to_owned)
            })
            .flatten();
        Ok(json!({ "runs": runs, "next": next }))
    }
);

action!(
    CancelRun,
    "jobs.cancel",
    "Stop a run of this workspace. An ended run stays as it ended.",
    "jobs:run",
    json!({ "type": "object", "properties": { "run": id_prop("A run id (jrn_…).") },
            "required": ["run"], "additionalProperties": false }),
    |deps, cx, input| cancel(deps, cx, required_str(&input, "run")?).await
);

/// A job, by its id or by its resource and name.
fn job_input() -> Value {
    json!({ "type": "object", "properties": {
        "job": id_prop("A job id (job_…)."),
        "resource": id_prop("The job's resource (res_…), with `name`."),
        "name": { "type": "string", "minLength": 1, "maxLength": 63,
                  "description": "The job's name in its resource, with `resource`." }
    }, "additionalProperties": false })
}

action!(
    ListJobs,
    "jobs.list",
    "List this workspace's jobs, newest first: each with its schedule, zone, command, process, suspension and failure count, and how its newest run ended. Of one resource when named; `state` keeps the failing, suspended or missed ones.",
    "jobs:read",
    json!({ "type": "object", "properties": {
        "resource": id_prop("A resource id (res_…)."),
        "state": { "type": "string", "enum": listing::STATES,
                   "description": "Only the `failing` (a failure count above 0), `suspended`, or `missed` (its newest run missed) jobs." },
        "before": id_prop("A job id: list the jobs before it."),
        "limit": { "type": "integer", "minimum": 1, "maximum": 100 }
    }, "additionalProperties": false }),
    |deps, cx, input| {
        listing::list(
            deps,
            cx.workspace,
            input["resource"].as_str(),
            input["state"].as_str(),
            input["before"].as_str(),
            input["limit"].as_i64().unwrap_or(25),
        )
        .await
    }
);

action!(
    GetJob,
    "jobs.get",
    "Show one job of this workspace: its schedule, zone, command and process, its suspension and failure count, how its newest run ended, and its next five occurrences (in UTC). Name the job by its id, or by its resource and name.",
    "jobs:read",
    job_input(),
    |deps, cx, input| {
        let job = suspend::named(deps, cx, &input).await?;
        listing::get(deps, cx.workspace, &job, time::OffsetDateTime::now_utc()).await
    }
);

action!(
    TriggerJob,
    "jobs.trigger",
    "Run a job of this workspace now, once: its command, variables, mode and deadline as its current release has them, on its resource's target, as a one-off run in the job's history (trigger `manual`). Its schedule, suspension and failure count are unchanged. In a protected environment it also needs `jobs:run-protected`. Name the job by its id, or by its resource and name.",
    "jobs:run",
    {
        let mut schema = job_input();
        schema["properties"]["key"] = json!({ "type": "string", "minLength": 1, "maxLength": 128,
            "description": "An idempotency key: the same key starts one run." });
        schema
    },
    |deps, cx, input| trigger(deps, cx, &input).await
);

/// A server's task: the server, and the task by its name.
fn server_task_input(with: Value) -> Value {
    let mut schema = json!({ "type": "object", "properties": {
        "server": id_prop("A server of this workspace: the server (srv_…) or its target (tgt_…)."),
        "task": { "type": "string", "minLength": 1, "maxLength": 41,
                  "description": "The task: a built-in one (engine.prune, os.updates_check) or a host task's name." }
    }, "required": ["server", "task"], "additionalProperties": false });
    if let (Some(props), Value::Object(more)) = (schema["properties"].as_object_mut(), with) {
        props.extend(more);
    }
    schema
}

action!(
    ListServerTasks,
    "jobs.server_tasks.list",
    "List a server's built-in maintenance tasks (engine.prune: the images nothing needs; os.updates_check: the pending updates, security ones apart), each with its schedule, zone, suspension, failure count and how its newest run ended.",
    "jobs:read",
    json!({ "type": "object", "properties": {
        "server": id_prop("A server of this workspace: the server (srv_…) or its target (tgt_…).")
    }, "required": ["server"], "additionalProperties": false }),
    |deps, cx, input| server_tasks::list(deps, cx, &input).await
);

action!(
    UpdateServerTask,
    "jobs.server_tasks.update",
    "Change a server's built-in task: its schedule (five fields or a macro), its zone, or whether it is suspended. Answers the task with its next five occurrences.",
    "jobs:write",
    server_task_input(json!({
        "schedule": { "type": "string", "minLength": 1, "maxLength": 128 },
        "timezone": { "type": ["string", "null"], "maxLength": 64,
                      "description": "An IANA zone; null for UTC." },
        "suspended": { "type": "boolean" }
    })),
    |deps, cx, input| server_tasks::update(deps, cx, &input).await
);

action!(
    TriggerServerTask,
    "jobs.server_tasks.trigger",
    "Run a server's built-in task now, once: its run is in the task's history (trigger manual) and fails or succeeds as a scheduled one would.",
    "jobs:run",
    server_task_input(json!({})),
    |deps, cx, input| server_tasks::trigger(deps, cx, &input).await
);

action!(
    HostTasksFlag,
    "jobs.host_tasks.flag",
    "Turn a workspace server's host tasks on or off (off by default): commands run on the server itself, outside every container, as root or the host user named here. Audited. Never on a platform server.",
    "jobs:host-tasks",
    json!({ "type": "object", "properties": {
        "server": id_prop("A server of this workspace: the server (srv_…) or its target (tgt_…)."),
        "enabled": { "type": "boolean" },
        "run_as": { "type": "string", "minLength": 1, "maxLength": 32,
                    "description": "The host user host tasks run as (root by default)." }
    }, "required": ["server", "enabled"], "additionalProperties": false }),
    |deps, cx, input| host_tasks::set_flag(deps, cx, &input).await
);

action!(
    CreateServerTask,
    "jobs.server_tasks.create",
    "Add a host task to a workspace server whose host tasks are on: a command, or a script of at most 64 KiB run as `sh -c`, on the server itself, with a timeout (an hour by default) and a schedule or none (run now only). Audited.",
    "jobs:host-tasks",
    json!({ "type": "object", "properties": {
        "server": id_prop("A server of this workspace: the server (srv_…) or its target (tgt_…)."),
        "name": { "type": "string", "minLength": 1, "maxLength": 41 },
        "command": { "type": "array", "minItems": 1, "maxItems": 256,
                     "items": { "type": "string", "maxLength": 8192 } },
        "script": { "type": "string", "minLength": 1, "maxLength": 65536 },
        "timeout_s": { "type": "integer", "minimum": 1, "maximum": MAX_RUN_DEADLINE_S },
        "schedule": { "type": "string", "minLength": 1, "maxLength": 128 },
        "timezone": { "type": "string", "maxLength": 64 }
    }, "required": ["server", "name"], "additionalProperties": false }),
    |deps, cx, input| host_tasks::create(deps, cx, &input).await
);

action!(
    DeleteServerTask,
    "jobs.server_tasks.delete",
    "Remove a host task from a workspace server (a built-in task cannot go: suspend it). Audited.",
    "jobs:host-tasks",
    json!({ "type": "object", "properties": {
        "server": id_prop("A server of this workspace: the server (srv_…) or its target (tgt_…)."),
        "task": { "type": "string", "minLength": 1, "maxLength": 41 }
    }, "required": ["server", "task"], "additionalProperties": false }),
    |deps, cx, input| host_tasks::delete(deps, cx, &input).await
);

action!(
    SuspendJob,
    "jobs.suspend",
    "Suspend a scheduled job of this workspace: it fires nothing on its target until it is resumed. A run already going goes on. Name the job by its id, or by its resource and name.",
    "jobs:write",
    job_input(),
    |deps, cx, input| suspend::set(deps, cx, &input, true).await
);

action!(
    ResumeJob,
    "jobs.resume",
    "Resume a suspended job of this workspace: it fires from its next occurrence (none that passed while it was suspended runs). Its failure count stays: its next success sends job.recovered.",
    "jobs:write",
    job_input(),
    |deps, cx, input| suspend::set(deps, cx, &input, false).await
);

/// The first process of the resource's spec, when the run names none.
fn first_process(spec: &Value) -> Option<String> {
    spec.pointer("/processes/0/name")
        .or_else(|| spec.pointer("/workload/processes/0/name"))
        .and_then(Value::as_str)
        .map(str::to_owned)
}

/// The permission a run in a protected environment needs besides `jobs:run` (spec 040 decision
/// 20): owners and admins hold it, and a custom role may.
pub(crate) const RUN_PROTECTED: &str = "jobs:run-protected";

/// Whether `resource`'s environment is protected; when it is, `cx` must hold
/// [`RUN_PROTECTED`] too (spec 040 decision 20, A-H19-9). An environment the catalog does not
/// know refuses the run: it fails closed.
async fn protected(
    deps: &Deps,
    cx: &ActionContext,
    resource: &ever_one_resources_api::slots::ResourceSnapshot,
) -> Result<bool, OneError> {
    let environment = deps
        .catalog
        .environment(cx.workspace, &resource.environment_id)
        .await?
        .ok_or_else(|| OneError::not_found(format!("environment {}", resource.environment_id)))?;
    if environment.protected {
        deps.tenancy
            .authorize(&cx.principal, cx.workspace, RUN_PROTECTED)
            .await
            .map_err(|e| match e {
                OneError::Forbidden(why) => OneError::forbidden(format!(
                    "`{}` is protected, and a run there needs `{RUN_PROTECTED}`: {why}",
                    environment.name
                )),
                e => e,
            })?;
    }
    Ok(environment.protected)
}

/// Where a run goes: the resource, whether its environment is protected, its target, the process
/// and the subject there.
struct Placed {
    resource: ever_one_resources_api::slots::ResourceSnapshot,
    protected: bool,
    target: String,
    process: String,
    subject: Subject,
}

/// The resource `input` names, placed on a target that runs one-off commands.
async fn placed(deps: &Deps, cx: &ActionContext, input: &Value) -> Result<Placed, OneError> {
    let resource_id = required_str(input, "resource")?;
    let resource = deps
        .specs
        .get(resource_id)
        .await?
        .filter(|r| r.workspace == cx.workspace && !r.deleted)
        .ok_or_else(|| OneError::not_found(format!("resource {resource_id}")))?;
    // Before anything about the target: a protected environment refuses first.
    let protected = protected(deps, cx, &resource).await?;
    let placement = resource.placement.as_ref().ok_or_else(|| {
        OneError::invalid(format!(
            "`{}` is not placed on a target: deploy it first",
            resource.name
        ))
    })?;
    let row = deps
        .directory
        .resolve(&placement.target)
        .await?
        .ok_or_else(|| OneError::invalid("the target the resource is placed on is gone"))?;
    let adapter = deps
        .targets
        .get(row.kind)
        .ok_or_else(|| OneError::invalid(format!("no adapter runs {:?} targets here", row.kind)))?;
    if !adapter.capabilities(&row).jobs_one_off {
        return Err(OneError::invalid(format!(
            "the target `{}` does not run one-off commands",
            row.name
        )));
    }
    // Inside a replica (spec 040 decision 16): only where the target runs commands there, and
    // with the replica's own limits.
    if input["mode"] == "exec" {
        if !adapter.capabilities(&row).jobs_exec_mode {
            return Err(OneError::invalid(format!(
                "the target `{}` does not run commands inside a replica",
                row.name
            )));
        }
        if u32_of(input, "cpu_millis").unwrap_or(0) > 0
            || u32_of(input, "memory_mib").unwrap_or(0) > 0
        {
            return Err(OneError::invalid(
                "a run inside a replica counts against the replica's limits: give no `cpu_millis` or `memory_mib`",
            ));
        }
    }
    // The app kind's one process is named after its resource (spec 022).
    let process = input["process"].as_str().map_or_else(
        || first_process(&resource.spec).unwrap_or_else(|| resource.name.clone()),
        str::to_owned,
    );
    let mut subject = Subject::new(
        resource.workspace,
        resource.project_id.clone(),
        resource.environment_id.clone(),
        resource.id.clone(),
    );
    if let Some(label) =
        ever_one_deploy_api::PreviewRef::from_key(&resource.ref_key).map(|p| p.label())
    {
        subject = subject.with_instance(label);
    }
    Ok(Placed {
        resource,
        protected,
        target: row.id,
        process,
        subject,
    })
}

fn u32_of(input: &Value, field: &str) -> Option<u32> {
    input[field].as_u64().and_then(|v| u32::try_from(v).ok())
}

/// Runs the job `input` names now (spec 040 decision 28, `jobs.trigger`): a one-off run of its
/// definition in its current release, recorded as the job's (`manual`).
async fn trigger(deps: &Deps, cx: &ActionContext, input: &Value) -> Result<Value, OneError> {
    use ever_one_deploy_api::workload::JobMode;
    let job = suspend::named(deps, cx, input).await?;
    let (resource, name, release): (String, String, Option<String>) = sqlx::query_as(
        "SELECT resource_id, name, release_id FROM p_jobs.jobs WHERE id = $1 AND workspace_id = $2",
    )
    .bind(&job)
    .bind(cx.workspace.to_string())
    .fetch_one(&deps.pool)
    .await
    .map_err(store::pg)?;
    let release = release.ok_or_else(|| {
        OneError::invalid(format!(
            "job `{name}` is in no release yet: deploy its resource first"
        ))
    })?;
    let info = deps
        .catalog
        .release(cx.workspace, &release)
        .await?
        .ok_or_else(|| OneError::not_found(format!("release {release}")))?;
    let definition = info
        .workload
        .jobs
        .iter()
        .find(|j| j.name == name)
        .ok_or_else(|| OneError::invalid(format!("job `{name}` is not in its release")))?;
    let mut ask = json!({
        "resource": resource,
        "process": definition.process,
        "command": definition.argv(),
        "timeout_s": definition.active_deadline_s,
    });
    if definition.mode == JobMode::Exec {
        ask["mode"] = json!("exec");
    } else if let Some(limits) = &definition.resources {
        ask["cpu_millis"] = json!(limits.cpu_millis);
        ask["memory_mib"] = json!(limits.memory_mib);
    }
    if let Some(key) = input["key"].as_str() {
        ask["key"] = json!(key);
    }
    start_as(deps, cx, &ask, Some(&job), "manual").await
}

/// Starts a run (or finds the one its key started): `{id, program, replayed}`.
async fn start(deps: &Deps, cx: &ActionContext, input: &Value) -> Result<Value, OneError> {
    start_as(deps, cx, input, None, "api").await
}

/// [`start`], as a run of `job` when it is one, with `trigger`.
async fn start_as(
    deps: &Deps,
    cx: &ActionContext,
    input: &Value,
    job: Option<&str>,
    trigger: &str,
) -> Result<Value, OneError> {
    let starter = deps
        .starter
        .as_ref()
        .ok_or_else(|| OneError::NotConfigured("the programs engine is not running".into()))?;
    let Placed {
        resource,
        protected,
        target,
        process,
        subject,
    } = placed(deps, cx, input).await?;
    let command: Vec<String> = input["command"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    let deadline_s = u32_of(input, "timeout_s").unwrap_or(DEFAULT_RUN_DEADLINE_S);
    let key = input["key"].as_str();
    let mut tx = deps.pool.begin().await.map_err(store::pg)?;
    if let Some(key) = key
        && let Some(id) = store::by_request_key(&mut tx, cx.workspace, &resource.id, key).await?
    {
        return Ok(json!({ "id": id, "replayed": true }));
    }
    let id = format!("jrn_{}", ulid::Ulid::new().to_string().to_lowercase());
    let requested_by = cx.principal.account().map(|a| a.to_string());
    store::insert(
        &mut tx,
        &store::NewRun {
            id: &id,
            workspace: cx.workspace,
            project: Some(&resource.project_id),
            environment: Some(&resource.environment_id),
            resource: &resource.id,
            trigger,
            request_key: key,
            process: Some(&process),
            command: &command,
            target: &target,
            release: resource.current_release_id.as_deref(),
            deadline_s,
            requested_by: requested_by.as_deref(),
            job,
        },
    )
    .await?;
    let program = starter
        .start::<Run>(
            &mut tx,
            Some(&resource.id),
            &RunProgramState {
                run: id.clone(),
                workspace: cx.workspace,
                target,
                subject,
                process,
                command,
                deadline_s,
                cpu_millis: u32_of(input, "cpu_millis").unwrap_or(0),
                memory_mib: u32_of(input, "memory_mib").unwrap_or(0),
                target_ref: None,
                started_at: None,
                exec: input["mode"] == "exec",
                job: job.map(str::to_owned),
                host_as: None,
            },
            StartOptions {
                workspace: Some(cx.workspace),
                created_by: requested_by.clone(),
                on_conflict: None,
            },
        )
        .await?;
    store::set_program(&mut tx, &id, program.id.as_str()).await?;
    let entry = ever_one_audit::Entry::new(&cx.principal, "jobs.run")
        .target(id.clone())
        .data(json!({ "resource_id": resource.id, "process": input["process"], "argc": input["command"].as_array().map_or(0, Vec::len), "protected": protected, "mode": input["mode"].as_str().unwrap_or("container") }))
        .in_workspace(cx.workspace);
    ever_one_audit::record(&mut tx, &entry)
        .await
        .map_err(OneError::from)?;
    let fields = store::event(&mut tx, &id).await?;
    OutboxWriter::append(
        &mut tx,
        &ever_one_core::PendingEvent::new(store::topic(cx.workspace), "job.run.queued", fields),
    )
    .await
    .map_err(OneError::from)?;
    tx.commit().await.map_err(store::pg)?;
    Ok(json!({ "id": id, "program": program.id.as_str(), "replayed": false }))
}

/// Cancels a run: its program's cancel signal (the program stops it on the target).
async fn cancel(deps: &Deps, cx: &ActionContext, run: &str) -> Result<Value, OneError> {
    let starter = deps
        .starter
        .as_ref()
        .ok_or_else(|| OneError::NotConfigured("the programs engine is not running".into()))?;
    let row = store::row(&deps.pool, run)
        .await?
        .filter(|r| r.workspace == cx.workspace)
        .ok_or_else(|| OneError::not_found(format!("run {run}")))?;
    if store::ENDED.contains(&row.status.as_str()) || row.status == "unknown" {
        return store::get(&deps.pool, cx.workspace, run).await;
    }
    if let Some(program) = &row.program_id {
        let mut conn = deps.pool.acquire().await.map_err(store::pg)?;
        let id = ever_one_programs::ProgramId::parse(program)?;
        starter
            .signal(&mut conn, &id, ever_one_programs::CANCEL)
            .await?;
    }
    store::get(&deps.pool, cx.workspace, run).await
}

/// Every action of the plugin.
pub(crate) fn all(deps: &Deps) -> Vec<Arc<dyn Action>> {
    with(Some(deps))
}

/// The actions' descriptions without a running plugin (running one answers "not started").
pub(crate) fn described() -> Vec<Arc<dyn Action>> {
    with(None)
}

fn with(deps: Option<&Deps>) -> Vec<Arc<dyn Action>> {
    let d = || deps.cloned();
    vec![
        Arc::new(RunCommand(d())),
        Arc::new(ListJobs(d())),
        Arc::new(GetJob(d())),
        Arc::new(TriggerJob(d())),
        Arc::new(ListServerTasks(d())),
        Arc::new(UpdateServerTask(d())),
        Arc::new(TriggerServerTask(d())),
        Arc::new(HostTasksFlag(d())),
        Arc::new(CreateServerTask(d())),
        Arc::new(DeleteServerTask(d())),
        Arc::new(GetRun(d())),
        Arc::new(ListRuns(d())),
        Arc::new(CancelRun(d())),
        Arc::new(SuspendJob(d())),
        Arc::new(ResumeJob(d())),
    ]
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::first_process;

    #[test]
    fn a_run_without_a_process_takes_the_workloads_first() {
        assert_eq!(
            first_process(&json!({ "processes": [{ "name": "web" }, { "name": "worker" }] })),
            Some("web".into())
        );
        assert_eq!(first_process(&json!({})), None);
    }
}
