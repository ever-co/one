//! The plugin's actions (spec 082 decision 12 and plan D1): the assistant's tools, `/v1/actions`,
//! MCP, and the routes under `/v1/flows`. One implementation each; the permission is checked and
//! the input validated against the schema before a body runs.

use std::sync::Arc;

use async_trait::async_trait;
use ever_one_core::OneError;
use ever_one_flow_api::validate::Kinds;
use ever_one_flow_api::{doc, template};
use ever_one_plugin_api::actions::required_str;
use ever_one_plugin_api::{Action, ActionContext};
use serde_json::{Value, json};
use sqlx::Row;

use crate::save::{self, SaveInput};
use crate::store::{self, ListFilter, pg};
use crate::{Deps, errors, kinds};

macro_rules! action {
    ($ty:ident, $name:literal, $desc:literal, $perm:literal, $destructive:literal, $schema:expr, |$deps:ident, $cx:ident, $input:ident| $body:expr) => {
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
            fn destructive(&self) -> bool {
                $destructive
            }
            async fn run(&self, $cx: &ActionContext, $input: Value) -> Result<Value, OneError> {
                let $deps = self.0.as_ref().ok_or_else(|| {
                    OneError::NotConfigured("the flows plugin is not started".into())
                })?;
                $body
            }
        }
    };
}

/// The largest page a list answers.
pub(crate) const MAX_LIMIT: i64 = 200;
/// The page a list answers without a `limit`.
pub(crate) const DEFAULT_LIMIT: i64 = 50;
/// The longest document text an action takes (the document's own limit).
const MAX_TEXT: usize = doc::MAX_BYTES;

fn workflow_prop() -> Value {
    json!({ "type": "string", "minLength": 1, "maxLength": 64, "description": "The workflow's id (wfl_…)." })
}

fn version_prop() -> Value {
    json!({ "type": "integer", "minimum": 1, "maximum": 1_000_000, "description": "A version number (default: the current one)." })
}

fn document_props() -> Value {
    json!({
        "document": { "type": "object", "description": "The workflow document (ever-flow/v1; `flows.kinds` lists the kinds and their schemas)." },
        "text": { "type": "string", "maxLength": MAX_TEXT, "description": "The document as JSON or YAML text, instead of `document`." }
    })
}

fn opt_str(input: &Value, field: &str) -> Option<String> {
    input.get(field).and_then(Value::as_str).map(str::to_owned)
}

fn version_of(input: &Value) -> Result<Option<i32>, OneError> {
    input
        .get("version")
        .and_then(Value::as_i64)
        .map(|v| i32::try_from(v).map_err(|_| errors::invalid("`version` is too large")))
        .transpose()
}

fn with_document(base: &Value) -> Value {
    let mut schema = base.clone();
    if let (Some(props), Some(extra)) = (
        schema["properties"].as_object_mut(),
        document_props().as_object(),
    ) {
        for (k, v) in extra {
            props.insert(k.clone(), v.clone());
        }
    }
    schema
}

action!(
    List,
    "flows.list",
    "List the workspace's workflows: name, triggers, state (active, paused), the current version, who saved it, and whether a kind it uses needs a plugin that is not installed.",
    "flows:read",
    false,
    json!({ "type": "object", "properties": {
        "project": { "type": "string", "minLength": 1, "maxLength": 64, "description": "Only this project's workflows." },
        "state": { "type": "string", "enum": ["active", "paused"] },
        "limit": { "type": "integer", "minimum": 1, "maximum": MAX_LIMIT, "description": "Page size (default 50)." },
        "cursor": { "type": "string", "maxLength": 64, "description": "The `next` of the previous page." }
    }, "additionalProperties": false }),
    |deps, cx, input| {
        let filter = ListFilter {
            project: opt_str(&input, "project"),
            state: opt_str(&input, "state"),
            cursor: opt_str(&input, "cursor"),
            limit: input
                .get("limit")
                .and_then(Value::as_i64)
                .unwrap_or(DEFAULT_LIMIT)
                .clamp(1, MAX_LIMIT),
        };
        let (workflows, next) = store::workflows(deps, cx.workspace, &filter).await?;
        let listed: Vec<Value> = workflows.iter().map(|w| store::view(deps, w)).collect();
        Ok(json!({ "workflows": listed, "next": next }))
    }
);

action!(
    Get,
    "flows.get",
    "Show one workflow: its document (the current version, or the one asked for), its triggers and hooks, and what it needs that is not installed.",
    "flows:read",
    false,
    json!({ "type": "object", "properties": {
        "workflow": workflow_prop(),
        "version": version_prop()
    }, "required": ["workflow"], "additionalProperties": false }),
    |deps, cx, input| {
        let id = required_str(&input, "workflow")?;
        let mut conn = deps.pool.acquire().await.map_err(pg)?;
        let workflow = store::live_workflow(&mut conn, cx.workspace, id).await?;
        let wanted = version_of(&input)?.unwrap_or(workflow.current_version);
        let version = store::version(&mut conn, id, wanted)
            .await?
            .ok_or_else(|| OneError::not_found(format!("version {wanted} of `{id}`")))?;
        let mut out = store::view(deps, &workflow);
        out["document"] = version.document.clone().unwrap_or(Value::Null);
        out["shown_version"] = json!(version.number);
        out["shown_hash"] = json!(version.hash);
        out["trigger_rows"] = Value::Array(store::triggers(&mut conn, id).await?);
        Ok(out)
    }
);

action!(
    Save,
    "flows.save",
    "Save a workflow: a new one, or a new version of `workflow`. The document is checked against the installed kinds and your permissions (a run acts with the rights of who saved it); an unchanged document makes no new version. A new webhook trigger's hook is answered with the address that reveals its secret, once, over REST; the secret itself is never in this answer.",
    "flows:write",
    false,
    with_document(&json!({ "type": "object", "properties": {
        "workflow": workflow_prop(),
        "project": { "type": "string", "minLength": 1, "maxLength": 64, "description": "The project a new workflow belongs to (default: the whole workspace)." },
        "paused": { "type": "boolean", "description": "A new workflow starts paused." },
        "take_over": { "type": "boolean", "description": "Save a new version even when the document is unchanged, held to your own rights: how a workflow whose saver lost access is taken over." }
    }, "additionalProperties": false })),
    |deps, cx, input| {
        let document = save::document_of(&input)?;
        save::save(
            deps,
            cx,
            SaveInput {
                workflow: opt_str(&input, "workflow"),
                document,
                project: opt_str(&input, "project"),
                paused: input
                    .get("paused")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                take_over: input
                    .get("take_over")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
            },
        )
        .await
    }
);

action!(
    Validate,
    "flows.validate",
    "Check a workflow document without saving it: every problem (with its code and the path of the part it is about), the canonical hash, and what it needs that is not installed.",
    "flows:read",
    false,
    with_document(&json!({ "type": "object", "properties": {}, "additionalProperties": false })),
    |deps, cx, input| validate(deps, cx, &input).await
);

action!(
    Versions,
    "flows.versions.list",
    "List a workflow's saved versions, newest first: number, hash, kinds, the permissions its steps need, who saved it and when.",
    "flows:read",
    false,
    json!({ "type": "object", "properties": { "workflow": workflow_prop() },
            "required": ["workflow"], "additionalProperties": false }),
    |deps, cx, input| {
        let id = required_str(&input, "workflow")?;
        let mut conn = deps.pool.acquire().await.map_err(pg)?;
        store::live_workflow(&mut conn, cx.workspace, id).await?;
        let versions: Vec<Value> = store::versions(&mut conn, id)
            .await?
            .iter()
            .map(store::Version::view)
            .collect();
        Ok(json!({ "versions": versions }))
    }
);

action!(
    VersionGet,
    "flows.versions.get",
    "Show one saved version of a workflow, with its document.",
    "flows:read",
    false,
    json!({ "type": "object", "properties": {
        "workflow": workflow_prop(),
        "version": version_prop()
    }, "required": ["workflow", "version"], "additionalProperties": false }),
    |deps, cx, input| {
        let id = required_str(&input, "workflow")?;
        let mut conn = deps.pool.acquire().await.map_err(pg)?;
        store::live_workflow(&mut conn, cx.workspace, id).await?;
        let wanted = version_of(&input)?.ok_or_else(|| errors::invalid("`version` is required"))?;
        store::version(&mut conn, id, wanted)
            .await?
            .map(|v| v.view())
            .ok_or_else(|| OneError::not_found(format!("version {wanted} of `{id}`")))
    }
);

action!(
    Pause,
    "flows.pause",
    "Pause a workflow: no trigger starts it until it is resumed (runs already going finish), and an event committed while it is paused never does.",
    "flows:write",
    false,
    json!({ "type": "object", "properties": {
        "workflow": workflow_prop(),
        "reason": { "type": "string", "maxLength": 500, "description": "Why, for the people who read the list." }
    }, "required": ["workflow"], "additionalProperties": false }),
    |deps, cx, input| {
        set_state(
            deps,
            cx,
            required_str(&input, "workflow")?,
            "paused",
            input.get("reason").and_then(Value::as_str),
        )
        .await
    }
);

action!(
    Resume,
    "flows.resume",
    "Resume a paused workflow: its triggers start it again, for the events committed from now on; one committed before and not yet taken is recorded skipped (workflow_resumed), never run. It runs with its saver's rights, so you need every permission its steps need.",
    "flows:write",
    false,
    json!({ "type": "object", "properties": { "workflow": workflow_prop() },
            "required": ["workflow"], "additionalProperties": false }),
    |deps, cx, input| set_state(deps, cx, required_str(&input, "workflow")?, "active", None).await
);

action!(
    Delete,
    "flows.delete",
    "Delete a workflow: its triggers stop and its webhook addresses go; its versions and runs are kept for the record.",
    "flows:write",
    true,
    json!({ "type": "object", "properties": { "workflow": workflow_prop() },
            "required": ["workflow"], "additionalProperties": false }),
    |deps, cx, input| delete(deps, cx, required_str(&input, "workflow")?).await
);

action!(
    HooksRotate,
    "flows.hooks.rotate",
    "Give a webhook trigger's hook a new secret: calls signed with the old one fail from now on. The answer is the hook's address and where you fetch the new secret, once, over REST; the secret never goes through the assistant.",
    "flows:write",
    true,
    json!({ "type": "object", "properties": {
        "workflow": workflow_prop(),
        "hook": { "type": "string", "minLength": 1, "maxLength": 64, "description": "The hook's id (wfh_…), from the workflow's trigger rows." }
    }, "required": ["workflow", "hook"], "additionalProperties": false }),
    |deps, cx, input| {
        crate::hooks::rotate(
            deps,
            &cx.principal,
            cx.workspace,
            required_str(&input, "workflow")?,
            required_str(&input, "hook")?,
        )
        .await
    }
);

action!(
    Export,
    "flows.export",
    "Export a workflow's document (the current version, or one asked for) as JSON or YAML; importing it gives the same document and hash.",
    "flows:read",
    false,
    json!({ "type": "object", "properties": {
        "workflow": workflow_prop(),
        "version": version_prop(),
        "format": { "type": "string", "enum": ["json", "yaml"], "description": "Default json." }
    }, "required": ["workflow"], "additionalProperties": false }),
    |deps, cx, input| {
        let id = required_str(&input, "workflow")?;
        let mut conn = deps.pool.acquire().await.map_err(pg)?;
        let workflow = store::live_workflow(&mut conn, cx.workspace, id).await?;
        let wanted = version_of(&input)?.unwrap_or(workflow.current_version);
        let stored = store::version(&mut conn, id, wanted)
            .await?
            .ok_or_else(|| OneError::not_found(format!("version {wanted} of `{id}`")))?;
        let document = doc::from_value(&stored.document.unwrap_or(Value::Null)).map_err(|_| {
            OneError::Internal(format!("stored version {wanted} of {id} does not read"))
        })?;
        let format = input
            .get("format")
            .and_then(Value::as_str)
            .unwrap_or("json");
        let text = if format == "yaml" {
            document.to_yaml()
        } else {
            format!(
                "{}\n",
                serde_json::to_string_pretty(&document.to_value())
                    .map_err(|e| OneError::Internal(e.to_string()))?
            )
        };
        Ok(json!({
            "workflow": id,
            "name": document.name,
            "version": wanted,
            "format": format,
            "hash": document.hash(),
            "text": text,
        }))
    }
);

action!(
    Import,
    "flows.import",
    "Import a workflow from a file's text (JSON or YAML) as a new workflow; the document is checked as on save.",
    "flows:write",
    false,
    json!({ "type": "object", "properties": {
        "text": { "type": "string", "minLength": 1, "maxLength": MAX_TEXT, "description": "The document as JSON or YAML text." },
        "project": { "type": "string", "minLength": 1, "maxLength": 64, "description": "The project it belongs to (default: the whole workspace)." },
        "paused": { "type": "boolean", "description": "It starts paused." }
    }, "required": ["text"], "additionalProperties": false }),
    |deps, cx, input| {
        let document = save::document_of(&json!({ "text": input["text"] }))?;
        save::save(
            deps,
            cx,
            SaveInput {
                workflow: None,
                document,
                project: opt_str(&input, "project"),
                paused: input
                    .get("paused")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                take_over: input
                    .get("take_over")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
            },
        )
        .await
    }
);

action!(
    KindsList,
    "flows.kinds",
    "List every step kind and trigger kind installed: id, owner plugin, title, the list editor's sentence, the JSON Schema of its inputs or filter, its outputs or fields, what it acts on, the permission it needs, and whether it is a stand-in (fallback). What an editor or an agent reads to write a valid workflow.",
    "flows:read",
    false,
    json!({ "type": "object", "properties": {}, "additionalProperties": false }),
    |deps, _cx, _input| Ok(kinds::describe(deps))
);

action!(
    Templates,
    "flows.templates.list",
    "List the workflow templates: those plugins ship and the workspace's own, each with its audience and the plugins it needs that are not installed (a template that needs one cannot be used yet).",
    "flows:read",
    false,
    json!({ "type": "object", "properties": {
        "audience": { "type": "string", "maxLength": 64, "description": "Only templates for this audience (`developers`, `operators`)." }
    }, "additionalProperties": false }),
    |deps, cx, input| templates(deps, cx, input.get("audience").and_then(Value::as_str)).await
);

fn run_prop() -> Value {
    json!({ "type": "string", "minLength": 1, "maxLength": 64, "description": "The run's id (wfr_…)." })
}

action!(
    Run,
    "flows.run",
    "Run a workflow now, with its inputs. The run acts with the rights of who saved the workflow, never more; it starts at once or waits behind a running one.",
    "flows:run",
    false,
    json!({ "type": "object", "properties": {
        "workflow": workflow_prop(),
        "inputs": { "type": "object", "description": "The run's inputs, by name (the document's `inputs`)." }
    }, "required": ["workflow"], "additionalProperties": false }),
    |deps, cx, input| {
        let inputs = input.get("inputs").cloned().unwrap_or_else(|| json!({}));
        crate::runs::start(deps, cx, required_str(&input, "workflow")?, &inputs).await
    }
);

action!(
    Cancel,
    "flows.cancel",
    "Cancel a run: the step it is on stops (the work it started too, where the step can stop it) and the run ends canceled. A finished run is left as it is.",
    "flows:run",
    true,
    json!({ "type": "object", "properties": { "run": run_prop() },
            "required": ["run"], "additionalProperties": false }),
    |deps, cx, input| crate::runs::cancel(deps, cx, required_str(&input, "run")?).await
);

action!(
    Replay,
    "flows.replay",
    "Replay a finished run from a step (default: the first that failed) with the same trigger and inputs; the steps before it keep their outputs. On the pinned version, or the latest when those steps did not change. Refused (`replay_too_old`) when the oldest run above it began more than seven days ago.",
    "flows:run",
    false,
    json!({ "type": "object", "properties": {
        "run": run_prop(),
        "from": { "type": "string", "maxLength": 40, "description": "The step to run again from." },
        "version": { "type": "string", "enum": ["pinned", "latest"], "description": "Default pinned." }
    }, "required": ["run"], "additionalProperties": false }),
    |deps, cx, input| {
        crate::runs::replay(
            deps,
            cx,
            required_str(&input, "run")?,
            input.get("from").and_then(Value::as_str),
            input.get("version").and_then(Value::as_str) == Some("latest"),
        )
        .await
    }
);

action!(
    RunsList,
    "flows.runs.list",
    "List the workspace's runs, newest first: workflow, version, trigger, status, whether a failure was handled, and work_may_still_run (true while work a step started may still be running after the step closed: until it is seen to stop, or for good when it cannot be asked).",
    "flows:read",
    false,
    json!({ "type": "object", "properties": {
        "workflow": workflow_prop(),
        "status": { "type": "string", "enum": ["queued", "running", "waiting", "succeeded", "failed", "canceled", "skipped", "refused"] },
        "limit": { "type": "integer", "minimum": 1, "maximum": MAX_LIMIT }
    }, "additionalProperties": false }),
    |deps, cx, input| {
        let limit = input
            .get("limit")
            .and_then(Value::as_i64)
            .unwrap_or(DEFAULT_LIMIT)
            .clamp(1, MAX_LIMIT);
        crate::runs::list(
            deps,
            cx.workspace,
            input.get("workflow").and_then(Value::as_str),
            input.get("status").and_then(Value::as_str),
            limit,
        )
        .await
    }
);

action!(
    RunsGet,
    "flows.runs.get",
    "Show one run with every step attempt: status, outputs (as people may see them: secret values hidden), error, log size and times. work_may_still_run is true while work a step started may still be running after the step closed: until it is seen to stop, or for good when it cannot be asked.",
    "flows:read",
    false,
    json!({ "type": "object", "properties": { "run": run_prop() },
            "required": ["run"], "additionalProperties": false }),
    |deps, cx, input| crate::runs::get(deps, cx.workspace, required_str(&input, "run")?).await
);

action!(
    RunsLogs,
    "flows.runs.logs",
    "A run's log lines (secret values redacted; at most 256 KiB per step attempt), one step's when named.",
    "flows:read",
    false,
    json!({ "type": "object", "properties": {
        "run": run_prop(),
        "step": { "type": "string", "maxLength": 40 }
    }, "required": ["run"], "additionalProperties": false }),
    |deps, cx, input| {
        crate::runs::logs(
            deps,
            cx.workspace,
            required_str(&input, "run")?,
            input.get("step").and_then(Value::as_str),
        )
        .await
    }
);

action!(
    RunsApprove,
    "flows.runs.approve",
    "Approve or reject a run's waiting approval step. You need the permission the step names (default flows:approve); a step marked not_saver refuses the workflow's saver.",
    "flows:read",
    false,
    json!({ "type": "object", "properties": {
        "run": run_prop(),
        "step": { "type": "string", "minLength": 1, "maxLength": 40 },
        "decision": { "type": "string", "enum": ["approve", "reject"] }
    }, "required": ["run", "step", "decision"], "additionalProperties": false }),
    |deps, cx, input| {
        crate::runs::approve(
            deps,
            cx,
            required_str(&input, "run")?,
            required_str(&input, "step")?,
            required_str(&input, "decision")? == "approve",
        )
        .await
    }
);

/// `flows.validate`.
async fn validate(deps: &Deps, cx: &ActionContext, input: &Value) -> Result<Value, OneError> {
    let parsed = match (
        input.get("document"),
        input.get("text").and_then(Value::as_str),
    ) {
        (Some(value), None) => doc::from_value(value),
        (None, Some(text)) => doc::parse(text),
        _ => {
            return Err(errors::invalid(
                "give the workflow as `document` (an object) or `text` (JSON or YAML), not both",
            ));
        }
    };
    let document = match parsed {
        Ok(document) => document,
        Err(problems) => return Ok(json!({ "valid": false, "problems": problems })),
    };
    let problems = crate::check::problems(deps, &cx.principal, cx.workspace, &document).await?;
    let kinds = Kinds::new(deps.steps.clone(), deps.triggers.clone());
    Ok(json!({
        "valid": problems.is_empty(),
        "problems": problems,
        "hash": document.hash(),
        "needs": template::needs(&document, &kinds),
    }))
}

/// Resuming lets a paused workflow run again with its saver's rights: whoever resumes it must
/// hold every permission its current version's steps need, as a saver must (the save-time
/// `permission.missing` rule).
async fn resume_check(deps: &Deps, cx: &ActionContext, id: &str) -> Result<(), OneError> {
    let mut conn = deps.pool.acquire().await.map_err(pg)?;
    let workflow = store::live_workflow(&mut conn, cx.workspace, id).await?;
    if workflow.state == "active" {
        return Ok(());
    }
    let needed = store::version(&mut conn, id, workflow.current_version)
        .await?
        .map(|v| v.permissions)
        .unwrap_or_default();
    drop(conn);
    let held = crate::check::permissions_of(deps, &cx.principal, cx.workspace).await?;
    let missing: Vec<String> = needed
        .iter()
        .filter(|p| !held.contains(*p))
        .map(|p| format!("`{p}`"))
        .collect();
    if missing.is_empty() {
        Ok(())
    } else {
        Err(OneError::forbidden(format!(
            "resuming lets this workflow run again with its saver's rights; you lack {}",
            missing.join(", ")
        )))
    }
}

/// `flows.pause` and `flows.resume`.
async fn set_state(
    deps: &Deps,
    cx: &ActionContext,
    id: &str,
    state: &str,
    reason: Option<&str>,
) -> Result<Value, OneError> {
    if state == "active" {
        resume_check(deps, cx, id).await?;
    }
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    let workflow = store::live_workflow(&mut tx, cx.workspace, id).await?;
    if workflow.state != state {
        sqlx::query(
            "UPDATE p_flows.workflows SET state = $2, paused_reason = $3
              WHERE id = $1 AND workspace_id = $4",
        )
        .bind(id)
        .bind(state)
        .bind(if state == "paused" { reason } else { None })
        .bind(cx.workspace.to_string())
        .execute(&mut *tx)
        .await
        .map_err(pg)?;
        if state == "active" {
            // Resumed: its triggers listen again from now (the time this transaction began), so
            // an event committed before, while it was paused or waiting to be taken, starts
            // nothing however late it comes; one a trigger matches is recorded `skipped`
            // (`workflow_resumed`), by `resumed_at`.
            for sql in [
                "UPDATE p_flows.triggers SET listening_since = now() WHERE workflow_id = $1",
                "UPDATE p_flows.workflows SET resumed_at = now() WHERE id = $1",
            ] {
                sqlx::query(sql)
                    .bind(id)
                    .execute(&mut *tx)
                    .await
                    .map_err(pg)?;
            }
        }
        let event = if state == "paused" {
            "flows.paused"
        } else {
            "flows.resumed"
        };
        store::announce(
            &mut tx,
            cx.workspace,
            event,
            json!({ "id": id, "state": state, "at": store::ts(Some(time::OffsetDateTime::now_utc())) }),
        )
        .await?;
        store::audit(
            &mut tx,
            &cx.principal,
            cx.workspace,
            if state == "paused" {
                "flows.pause"
            } else {
                "flows.resume"
            },
            id,
            json!({ "reason": reason }),
        )
        .await?;
    }
    tx.commit().await.map_err(pg)?;
    let mut conn = deps.pool.acquire().await.map_err(pg)?;
    let workflow = store::live_workflow(&mut conn, cx.workspace, id).await?;
    Ok(store::view(deps, &workflow))
}

/// `flows.delete`: soft; the trigger rows and hooks go, versions and runs stay.
async fn delete(deps: &Deps, cx: &ActionContext, id: &str) -> Result<Value, OneError> {
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    store::live_workflow(&mut tx, cx.workspace, id).await?;
    sqlx::query(
        "UPDATE p_flows.workflows SET deleted_at = now() WHERE id = $1 AND workspace_id = $2",
    )
    .bind(id)
    .bind(cx.workspace.to_string())
    .execute(&mut *tx)
    .await
    .map_err(pg)?;
    for table in ["triggers", "hooks"] {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "DELETE FROM p_flows.{table} WHERE workflow_id = $1"
        )))
        .bind(id)
        .execute(&mut *tx)
        .await
        .map_err(pg)?;
    }
    store::announce(
        &mut tx,
        cx.workspace,
        "flows.deleted",
        json!({ "id": id, "state": "deleted", "at": store::ts(Some(time::OffsetDateTime::now_utc())) }),
    )
    .await?;
    store::audit(
        &mut tx,
        &cx.principal,
        cx.workspace,
        "flows.delete",
        id,
        json!({}),
    )
    .await?;
    tx.commit().await.map_err(pg)?;
    Ok(json!({ "id": id, "deleted": true }))
}

/// `flows.templates.list`: the plugins' templates, then the workspace's own.
async fn templates(
    deps: &Deps,
    cx: &ActionContext,
    audience: Option<&str>,
) -> Result<Value, OneError> {
    let kinds = Kinds::new(deps.steps.clone(), deps.triggers.clone());
    let fits = |listed: &[String]| audience.is_none_or(|a| listed.iter().any(|l| l == a));
    let mut out = Vec::new();
    for t in deps.templates.all() {
        let audience: Vec<String> = t.audience.iter().map(|a| (*a).to_owned()).collect();
        if !fits(&audience) {
            continue;
        }
        let Ok(document) = t.parse() else {
            continue;
        };
        let needs = template::needs(&document, &kinds);
        out.push(json!({
            "id": t.id, "source": "plugin", "owner": t.owner, "title": t.title,
            "description": t.description, "audience": audience,
            "usable": needs.is_empty(), "needs": needs, "document": document.to_value(),
        }));
    }
    let mut conn = deps.pool.acquire().await.map_err(pg)?;
    let rows = sqlx::query(
        "SELECT id, name, audience, document, created_by, created_at FROM p_flows.templates
          WHERE workspace_id = $1 ORDER BY name, id",
    )
    .bind(cx.workspace.to_string())
    .fetch_all(&mut *conn)
    .await
    .map_err(pg)?;
    for row in rows {
        let audience: Vec<String> = row.try_get("audience").map_err(pg)?;
        if !fits(&audience) {
            continue;
        }
        let stored: Value = row.try_get("document").map_err(pg)?;
        let needs = doc::from_value(&stored)
            .map(|d| template::needs(&d, &kinds))
            .unwrap_or_default();
        let id: String = row.try_get("id").map_err(pg)?;
        let name: String = row.try_get("name").map_err(pg)?;
        out.push(json!({
            "id": id, "source": "workspace", "owner": Value::Null, "title": name,
            "description": "", "audience": audience,
            "usable": needs.is_empty(), "needs": needs, "document": stored,
        }));
    }
    Ok(json!({ "templates": out }))
}

/// Every action of the plugin.
pub(crate) fn all(deps: &Deps) -> Vec<Arc<dyn Action>> {
    with(Some(deps))
}

/// The actions' descriptions without a running plugin (the `OpenAPI` document of an unstarted
/// build): running one answers "not started".
pub(crate) fn described() -> Vec<Arc<dyn Action>> {
    with(None)
}

fn with(deps: Option<&Deps>) -> Vec<Arc<dyn Action>> {
    let d = || deps.cloned();
    vec![
        Arc::new(List(d())),
        Arc::new(Get(d())),
        Arc::new(Save(d())),
        Arc::new(Validate(d())),
        Arc::new(Versions(d())),
        Arc::new(VersionGet(d())),
        Arc::new(Pause(d())),
        Arc::new(Resume(d())),
        Arc::new(Delete(d())),
        Arc::new(HooksRotate(d())),
        Arc::new(Export(d())),
        Arc::new(Import(d())),
        Arc::new(KindsList(d())),
        Arc::new(Templates(d())),
        Arc::new(Run(d())),
        Arc::new(Cancel(d())),
        Arc::new(Replay(d())),
        Arc::new(RunsList(d())),
        Arc::new(RunsGet(d())),
        Arc::new(RunsLogs(d())),
        Arc::new(RunsApprove(d())),
    ]
}
