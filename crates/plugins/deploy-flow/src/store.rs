//! The flow records (`p_deploy_flow`), their events on topic `deploy-flow:<workspace>` and their
//! audit rows, each in the transaction of the write it announces.

use ever_one_core::{OneError, PendingEvent, Principal, WorkspaceId};
use ever_one_db::{DbError, OutboxWriter, PgPool};
use serde_json::{Value, json};
use sqlx::postgres::PgRow;
use sqlx::{PgConnection, Row};
use time::OffsetDateTime;

/// A storage failure.
pub(crate) fn pg(e: sqlx::Error) -> OneError {
    OneError::from(DbError::sql(e))
}

/// The topic of a workspace's flows.
pub(crate) fn topic(workspace: WorkspaceId) -> String {
    format!("deploy-flow:{workspace}")
}

/// What the topic shows of a flow event (spec 083 plan §2): never an input, a detection or a plan.
pub(crate) const FLOW_FIELDS: &[&str] = &["id", "status", "step", "op", "state", "at"];

/// The event types.
pub(crate) const DETECTED: &str = "deploy-flow.detected";
/// A plan was made or remade.
pub(crate) const PLANNED: &str = "deploy-flow.planned";
/// A create (or a retry) started its program.
pub(crate) const STARTED: &str = "deploy-flow.started";
/// A step of the create program changed state.
pub(crate) const STEP: &str = "deploy-flow.step";
/// The flow ended with its app created (and deployed, when the plan deployed it).
pub(crate) const SUCCEEDED: &str = "deploy-flow.succeeded";
/// The flow ended failed (or canceled).
pub(crate) const FAILED: &str = "deploy-flow.failed";

fn rfc3339(at: OffsetDateTime) -> String {
    at.format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_default()
}

/// Appends an event to the outbox in the caller's transaction.
pub(crate) async fn publish(
    tx: &mut PgConnection,
    workspace: WorkspaceId,
    kind: &str,
    payload: Value,
) -> Result<(), OneError> {
    OutboxWriter::append(
        &mut *tx,
        &PendingEvent::new(topic(workspace), kind, payload),
    )
    .await
    .map(|_| ())
    .map_err(OneError::from)
}

/// Records an audit entry in the caller's transaction.
pub(crate) async fn audit(
    tx: &mut PgConnection,
    principal: &Principal,
    workspace: WorkspaceId,
    action: &str,
    target: &str,
    data: Value,
) -> Result<(), OneError> {
    let entry = ever_one_audit::Entry::new(principal, action)
        .target(target.to_owned())
        .data(data)
        .in_workspace(workspace);
    ever_one_audit::record(tx, &entry)
        .await
        .map(|_| ())
        .map_err(OneError::from)
}

/// The event payload of a flow's state.
pub(crate) fn event(id: &str, status: &str) -> Value {
    json!({ "id": id, "status": status, "at": rfc3339(OffsetDateTime::now_utc()) })
}

/// A flow as stored (its principal, credential and idempotency columns stay here).
#[derive(Debug, Clone)]
pub(crate) struct Flow {
    pub(crate) id: String,
    pub(crate) created_by: String,
    pub(crate) surface: String,
    pub(crate) status: String,
    pub(crate) input: Value,
    pub(crate) detection: Option<Value>,
    pub(crate) findings: Value,
    pub(crate) plan: Option<Value>,
    pub(crate) plan_hash: Option<String>,
    pub(crate) program_id: Option<String>,
    pub(crate) result: Option<Value>,
    pub(crate) diagnosis: Option<Value>,
    pub(crate) created_at: OffsetDateTime,
    pub(crate) updated_at: OffsetDateTime,
    pub(crate) finished_at: Option<OffsetDateTime>,
    /// The principal the create program acts as: before create the detector's request; from
    /// create on a run on the creator's behalf, bounded by what they held then (ids only).
    pub(crate) principal: Value,
    /// The run of the create program (0 before create).
    pub(crate) run: i32,
    /// The credential that created the flow (`{ kind: api_key | session, id }`, never a secret):
    /// when it ends, the program's next step is refused.
    pub(crate) credential: Option<Value>,
}

const COLUMNS: &str = "id, created_by, surface, status, input, detection, findings, plan, \
    plan_hash, program_id, result, diagnosis, created_at, updated_at, finished_at, principal, run, \
    credential";

fn flow(r: &PgRow) -> Result<Flow, OneError> {
    Ok(Flow {
        id: r.try_get("id").map_err(pg)?,
        created_by: r.try_get("created_by").map_err(pg)?,
        surface: r.try_get("surface").map_err(pg)?,
        status: r.try_get("status").map_err(pg)?,
        input: r.try_get("input").map_err(pg)?,
        detection: r.try_get("detection").map_err(pg)?,
        findings: r.try_get("findings").map_err(pg)?,
        plan: r.try_get("plan").map_err(pg)?,
        plan_hash: r.try_get("plan_hash").map_err(pg)?,
        program_id: r.try_get("program_id").map_err(pg)?,
        result: r.try_get("result").map_err(pg)?,
        diagnosis: r.try_get("diagnosis").map_err(pg)?,
        created_at: r.try_get("created_at").map_err(pg)?,
        updated_at: r.try_get("updated_at").map_err(pg)?,
        finished_at: r.try_get("finished_at").map_err(pg)?,
        principal: r.try_get("principal").map_err(pg)?,
        run: r.try_get("run").map_err(pg)?,
        credential: r.try_get("credential").map_err(pg)?,
    })
}

impl Flow {
    /// What every surface shows of a flow.
    pub(crate) fn view(&self, steps: &[Value]) -> Value {
        json!({
            "id": self.id,
            "status": self.status,
            "surface": self.surface,
            "created_by": self.created_by,
            "created_at": rfc3339(self.created_at),
            "updated_at": rfc3339(self.updated_at),
            "finished_at": self.finished_at.map(rfc3339),
            "input": self.input,
            "detection": self.detection,
            "findings": self.findings,
            "plan": self.plan,
            "plan_hash": self.plan_hash,
            "program": self.program_id,
            "result": self.result,
            "diagnosis": self.diagnosis,
            "steps": steps,
        })
    }

    /// The short form a list shows.
    pub(crate) fn summary(&self) -> Value {
        json!({
            "id": self.id,
            "status": self.status,
            "surface": self.surface,
            "repository": self
                .input
                .get("repository")
                .or_else(|| self.input.get("detect").and_then(|d| d.get("repository"))),
            "kind": self.detection.as_ref().and_then(|d| d.get("kind")),
            "framework": self.detection.as_ref().and_then(|d| d.get("framework")),
            "created_at": rfc3339(self.created_at),
            "updated_at": rfc3339(self.updated_at),
        })
    }
}

/// A new flow, as detection leaves it.
pub(crate) struct NewFlow<'a> {
    pub(crate) id: &'a str,
    pub(crate) workspace: WorkspaceId,
    pub(crate) created_by: &'a str,
    pub(crate) principal: &'a Principal,
    pub(crate) surface: &'a str,
    pub(crate) input: &'a Value,
    pub(crate) detection: &'a Value,
    pub(crate) findings: &'a Value,
}

/// Inserts a `detected` flow.
pub(crate) async fn insert(tx: &mut PgConnection, new: &NewFlow<'_>) -> Result<(), OneError> {
    let principal = serde_json::to_value(new.principal).map_err(OneError::internal)?;
    sqlx::query(
        "INSERT INTO p_deploy_flow.flows
            (id, workspace_id, created_by, principal, surface, status, input, detection, findings)
         VALUES ($1, $2, $3, $4, $5, 'detected', $6, $7, $8)",
    )
    .bind(new.id)
    .bind(new.workspace.to_string())
    .bind(new.created_by)
    .bind(principal)
    .bind(new.surface)
    .bind(new.input)
    .bind(new.detection)
    .bind(new.findings)
    .execute(&mut *tx)
    .await
    .map_err(pg)?;
    Ok(())
}

/// One flow of the workspace (`FOR UPDATE` when `lock`).
pub(crate) async fn get(
    conn: &mut PgConnection,
    workspace: WorkspaceId,
    id: &str,
    lock: bool,
) -> Result<Option<Flow>, OneError> {
    let lock = if lock { " FOR UPDATE" } else { "" };
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM p_deploy_flow.flows WHERE workspace_id = $1 AND id = $2{lock}"
    )))
    .bind(workspace.to_string())
    .bind(id)
    .fetch_optional(&mut *conn)
    .await
    .map_err(pg)?
    .as_ref()
    .map(flow)
    .transpose()
}

/// What a plan writes on its flow.
pub(crate) struct NewPlan<'a> {
    /// The input as stored: the detect input (names, never values) and the choices.
    pub(crate) input: &'a Value,
    /// A new detection, when the plan detected again (overrides of the detect input).
    pub(crate) detection: Option<&'a Value>,
    pub(crate) plan: &'a Value,
    pub(crate) hash: &'a str,
    pub(crate) findings: &'a Value,
}

/// Records a plan on a `detected` or `planned` flow; `false` when the flow has moved on (a
/// create started it meanwhile), and nothing is written.
pub(crate) async fn set_plan(
    tx: &mut PgConnection,
    workspace: WorkspaceId,
    id: &str,
    new: &NewPlan<'_>,
) -> Result<bool, OneError> {
    let done = sqlx::query(
        "UPDATE p_deploy_flow.flows
            SET status = 'planned', input = $2, plan = $3, plan_hash = $4, findings = $5,
                detection = COALESCE($6, detection), updated_at = now()
          WHERE id = $1 AND status IN ('detected', 'planned') AND workspace_id = $7",
    )
    .bind(id)
    .bind(new.input)
    .bind(new.plan)
    .bind(new.hash)
    .bind(new.findings)
    .bind(new.detection)
    .bind(workspace.to_string())
    .execute(&mut *tx)
    .await
    .map_err(pg)?;
    Ok(done.rows_affected() == 1)
}

/// The steps of a flow, in order.
pub(crate) async fn steps(
    conn: &mut PgConnection,
    workspace: WorkspaceId,
    flow_id: &str,
) -> Result<Vec<Value>, OneError> {
    let rows = sqlx::query(
        "SELECT seq, op, subject, state, object_id, detail, error, started_at, finished_at
           FROM p_deploy_flow.steps
          WHERE flow_id = $1 AND EXISTS (SELECT 1 FROM p_deploy_flow.flows f WHERE f.id = $1 AND f.workspace_id = $2)
          ORDER BY seq",
    )
    .bind(flow_id)
    .bind(workspace.to_string())
    .fetch_all(&mut *conn)
    .await
    .map_err(pg)?;
    rows.iter()
        .map(|r| {
            let started: Option<OffsetDateTime> = r.try_get("started_at").map_err(pg)?;
            let finished: Option<OffsetDateTime> = r.try_get("finished_at").map_err(pg)?;
            Ok(json!({
                "seq": r.try_get::<i32, _>("seq").map_err(pg)?,
                "op": r.try_get::<String, _>("op").map_err(pg)?,
                "subject": r.try_get::<String, _>("subject").map_err(pg)?,
                "state": r.try_get::<String, _>("state").map_err(pg)?,
                "object": r.try_get::<Option<String>, _>("object_id").map_err(pg)?,
                "detail": r.try_get::<Value, _>("detail").map_err(pg)?,
                "error": r.try_get::<Option<String>, _>("error").map_err(pg)?,
                "started_at": started.map(rfc3339),
                "finished_at": finished.map(rfc3339),
            }))
        })
        .collect()
}

/// A page of the workspace's flows, newest first; `next` is the cursor of the following page.
pub(crate) async fn list(
    pool: &PgPool,
    workspace: WorkspaceId,
    status: Option<&str>,
    cursor: Option<&str>,
    limit: i64,
) -> Result<(Vec<Flow>, Option<String>), OneError> {
    let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM p_deploy_flow.flows f
          WHERE f.workspace_id = $1
            AND ($2::text IS NULL OR f.status = $2)
            AND ($3::text IS NULL OR (f.created_at, f.id) < (
                SELECT c.created_at, c.id FROM p_deploy_flow.flows c
                 WHERE c.workspace_id = $1 AND c.id = $3))
          ORDER BY f.created_at DESC, f.id DESC
          LIMIT $4"
    )))
    .bind(workspace.to_string())
    .bind(status)
    .bind(cursor)
    .bind(limit + 1)
    .fetch_all(pool)
    .await
    .map_err(pg)?;
    let mut flows: Vec<Flow> = rows.iter().map(flow).collect::<Result<_, _>>()?;
    let next = if flows.len() > usize::try_from(limit).unwrap_or(usize::MAX) {
        flows.pop();
        flows.last().map(|f| f.id.clone())
    } else {
        None
    };
    Ok((flows, next))
}

/// What one retention pass removed.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Pruned {
    pub(crate) unfinished: u64,
    pub(crate) finished: u64,
    pub(crate) keys: u64,
    pub(crate) values: u64,
}

/// Days a `detected` or `planned` flow is kept.
pub(crate) const KEEP_UNFINISHED_DAYS: i32 = 7;
/// Days a finished flow is kept.
pub(crate) const KEEP_FINISHED_DAYS: i32 = 90;
/// Days an idempotency key answers.
pub(crate) const KEEP_KEY_DAYS: i32 = 30;
/// Hours a sealed value may wait.
pub(crate) const KEEP_VALUE_HOURS: i32 = 24;

/// One retention pass (spec 083 plan §2).
pub(crate) async fn prune(pool: &PgPool) -> Result<Pruned, OneError> {
    let run = |sql: &'static str, bind: i32| async move {
        sqlx::query(sql)
            .bind(bind)
            .execute(pool)
            .await
            .map(|r| r.rows_affected())
            .map_err(pg)
    };
    Ok(Pruned {
        unfinished: run(
            "DELETE FROM p_deploy_flow.flows WHERE status IN ('detected', 'planned')
                AND created_at < now() - make_interval(days => $1)",
            KEEP_UNFINISHED_DAYS,
        )
        .await?,
        finished: run(
            "DELETE FROM p_deploy_flow.flows WHERE status IN ('succeeded', 'failed', 'canceled')
                AND coalesce(finished_at, updated_at) < now() - make_interval(days => $1)",
            KEEP_FINISHED_DAYS,
        )
        .await?,
        keys: run(
            "DELETE FROM p_deploy_flow.idempotency_keys
              WHERE created_at < now() - make_interval(days => $1)",
            KEEP_KEY_DAYS,
        )
        .await?
            // The flow row's own key (an older version's), emptied as it was.
            + run(
                "UPDATE p_deploy_flow.flows SET idempotency_key = NULL
                  WHERE idempotency_key IS NOT NULL
                    AND created_at < now() - make_interval(days => $1)",
                KEEP_KEY_DAYS,
            )
            .await?,
        values: run(
            "DELETE FROM p_deploy_flow.pending_values
              WHERE created_at < now() - make_interval(hours => $1)",
            KEEP_VALUE_HOURS,
        )
        .await?,
    })
}

/// Flows still `applying` `hours` after their last change, at most 100: their id, workspace and
/// program.
pub(crate) async fn stale_applying(
    conn: &mut PgConnection,
    hours: i32,
) -> Result<Vec<(String, String, Option<String>)>, OneError> {
    sqlx::query_as(
        "SELECT id, workspace_id, program_id FROM p_deploy_flow.flows
          WHERE status = 'applying' AND updated_at < now() - make_interval(hours => $1)
          ORDER BY updated_at LIMIT 100",
    )
    .bind(hours)
    .fetch_all(&mut *conn)
    .await
    .map_err(pg)
}

/// Ends a flow its program left `applying` as `failed`, with why; `false` when it is no longer
/// `applying` (its program finished it meanwhile), and nothing is written.
pub(crate) async fn fail_stale(
    tx: &mut PgConnection,
    workspace: WorkspaceId,
    id: &str,
    diagnosis: &Value,
) -> Result<bool, OneError> {
    let done = sqlx::query(
        "UPDATE p_deploy_flow.flows
            SET status = 'failed', diagnosis = $3, finished_at = now(), updated_at = now()
          WHERE workspace_id = $1 AND id = $2 AND status = 'applying'",
    )
    .bind(workspace.to_string())
    .bind(id)
    .bind(diagnosis)
    .execute(&mut *tx)
    .await
    .map_err(pg)?;
    if done.rows_affected() == 0 {
        return Ok(false);
    }
    delete_pending(tx, workspace, id, None).await?;
    Ok(true)
}

/// A step of a flow, as the create program reads it.
#[derive(Debug, Clone)]
pub(crate) struct StepRow {
    pub(crate) seq: i32,
    pub(crate) op: String,
    pub(crate) state: String,
    pub(crate) object_id: Option<String>,
    pub(crate) detail: Value,
}

/// The steps of a flow, in order.
pub(crate) async fn step_rows(
    conn: &mut PgConnection,
    workspace: WorkspaceId,
    flow: &str,
) -> Result<Vec<StepRow>, OneError> {
    sqlx::query(
        "SELECT seq, op, state, object_id, detail FROM p_deploy_flow.steps
          WHERE flow_id = $1 AND EXISTS (SELECT 1 FROM p_deploy_flow.flows f WHERE f.id = $1 AND f.workspace_id = $2)
          ORDER BY seq",
    )
    .bind(flow)
    .bind(workspace.to_string())
    .fetch_all(&mut *conn)
    .await
    .map_err(pg)?
    .iter()
    .map(|r| {
        Ok(StepRow {
            seq: r.try_get("seq").map_err(pg)?,
            op: r.try_get("op").map_err(pg)?,
            state: r.try_get("state").map_err(pg)?,
            object_id: r.try_get("object_id").map_err(pg)?,
            detail: r.try_get("detail").map_err(pg)?,
        })
    })
    .collect()
}

/// A step's new state.
#[derive(Debug, Clone)]
pub(crate) struct StepWrite {
    pub(crate) seq: i32,
    pub(crate) state: &'static str,
    pub(crate) object_id: Option<String>,
    pub(crate) detail: Option<Value>,
    pub(crate) error: Option<String>,
}

impl StepWrite {
    /// `seq` is now `state`.
    pub(crate) const fn new(seq: i32, state: &'static str) -> Self {
        Self {
            seq,
            state,
            object_id: None,
            detail: None,
            error: None,
        }
    }

    /// With the object it made or reused.
    pub(crate) fn object(mut self, id: String) -> Self {
        self.object_id = Some(id);
        self
    }

    /// With what else the step keeps (a project's slug, a deployment's program).
    pub(crate) fn detail(mut self, detail: Value) -> Self {
        self.detail = Some(detail);
        self
    }

    /// With why it failed (the action's words; never a value).
    pub(crate) fn error(mut self, why: &str) -> Self {
        self.error = Some(why.chars().take(2000).collect());
        self
    }
}

/// Writes a step's new state.
pub(crate) async fn write_step(
    tx: &mut PgConnection,
    workspace: WorkspaceId,
    flow: &str,
    write: &StepWrite,
) -> Result<(), OneError> {
    sqlx::query(
        "UPDATE p_deploy_flow.steps
            SET state = $3, object_id = COALESCE($4, object_id), detail = COALESCE($5, detail),
                error = $6, started_at = COALESCE(started_at, now()), finished_at = now()
          WHERE flow_id = $1 AND seq = $2 AND EXISTS (SELECT 1 FROM p_deploy_flow.flows f WHERE f.id = $1 AND f.workspace_id = $7)",
    )
    .bind(flow)
    .bind(write.seq)
    .bind(write.state)
    .bind(&write.object_id)
    .bind(&write.detail)
    .bind(&write.error)
    .bind(workspace.to_string())
    .execute(&mut *tx)
    .await
    .map_err(pg)?;
    Ok(())
}

/// Marks a step as begun (`write.state`, its `detail` merged into what the step keeps), in a
/// transaction of its own committed before a call that cannot be taken back.
pub(crate) async fn mark_running(
    tx: &mut PgConnection,
    workspace: WorkspaceId,
    flow: &str,
    write: &StepWrite,
) -> Result<(), OneError> {
    sqlx::query(
        "UPDATE p_deploy_flow.steps
            SET state = $3, detail = detail || COALESCE($4, '{}'::jsonb), error = NULL,
                started_at = COALESCE(started_at, now()), finished_at = NULL
          WHERE flow_id = $1 AND seq = $2 AND EXISTS (SELECT 1 FROM p_deploy_flow.flows f WHERE f.id = $1 AND f.workspace_id = $5)",
    )
    .bind(flow)
    .bind(write.seq)
    .bind(write.state)
    .bind(&write.detail)
    .bind(workspace.to_string())
    .execute(&mut *tx)
    .await
    .map_err(pg)?;
    Ok(())
}

/// A step event: the flow, the label, the operation's seq and its new state; never an input.
pub(crate) fn step_event(flow: &str, label: &str, write: &StepWrite) -> Value {
    json!({ "id": flow, "status": "applying", "step": label, "op": write.seq,
            "state": write.state, "at": rfc3339(OffsetDateTime::now_utc()) })
}

/// The sealed values waiting for their step, by name.
pub(crate) async fn pending_values(
    conn: &mut PgConnection,
    workspace: WorkspaceId,
    flow: &str,
) -> Result<std::collections::BTreeMap<String, String>, OneError> {
    sqlx::query(
        "SELECT name, sealed FROM p_deploy_flow.pending_values
          WHERE flow_id = $1 AND EXISTS (SELECT 1 FROM p_deploy_flow.flows f WHERE f.id = $1 AND f.workspace_id = $2)",
    )
    .bind(flow)
    .bind(workspace.to_string())
    .fetch_all(&mut *conn)
    .await
    .map_err(pg)?
    .iter()
    .map(|r| {
        Ok((
            r.try_get("name").map_err(pg)?,
            r.try_get("sealed").map_err(pg)?,
        ))
    })
    .collect()
}

/// Seals a given value's row (the create's transaction).
pub(crate) async fn insert_pending(
    tx: &mut PgConnection,
    workspace: WorkspaceId,
    flow: &str,
    name: &str,
    sealed: &str,
) -> Result<(), OneError> {
    sqlx::query(
        "INSERT INTO p_deploy_flow.pending_values (flow_id, name, sealed)
         SELECT $1, $2, $3 WHERE EXISTS (SELECT 1 FROM p_deploy_flow.flows f WHERE f.id = $1 AND f.workspace_id = $4)
         ON CONFLICT (flow_id, name) DO UPDATE SET sealed = EXCLUDED.sealed, created_at = now()",
    )
    .bind(flow)
    .bind(name)
    .bind(sealed)
    .bind(workspace.to_string())
    .execute(&mut *tx)
    .await
    .map_err(pg)?;
    Ok(())
}

/// Deletes a flow's pending values: `names`, or all of them.
pub(crate) async fn delete_pending(
    tx: &mut PgConnection,
    workspace: WorkspaceId,
    flow: &str,
    names: Option<&[String]>,
) -> Result<(), OneError> {
    sqlx::query(
        "DELETE FROM p_deploy_flow.pending_values
          WHERE flow_id = $1 AND ($2::text[] IS NULL OR name = ANY($2))
            AND EXISTS (SELECT 1 FROM p_deploy_flow.flows f WHERE f.id = $1 AND f.workspace_id = $3)",
    )
    .bind(flow)
    .bind(names)
    .bind(workspace.to_string())
    .execute(&mut *tx)
    .await
    .map_err(pg)?;
    Ok(())
}

/// The steps of a create, one per planned operation, all `pending`.
pub(crate) async fn insert_steps(
    tx: &mut PgConnection,
    workspace: WorkspaceId,
    flow: &str,
    ops: &[(i32, String, String)],
) -> Result<(), OneError> {
    for (seq, op, subject) in ops {
        sqlx::query(
            "INSERT INTO p_deploy_flow.steps (flow_id, seq, op, subject, state)
             SELECT $1, $2, $3, $4, 'pending' WHERE EXISTS (SELECT 1 FROM p_deploy_flow.flows f WHERE f.id = $1 AND f.workspace_id = $5)",
        )
        .bind(flow)
        .bind(seq)
        .bind(op)
        .bind(subject)
        .bind(workspace.to_string())
        .execute(&mut *tx)
        .await
        .map_err(pg)?;
    }
    Ok(())
}

/// A retry: every step that did not make or reuse its object runs again.
pub(crate) async fn reset_steps(
    tx: &mut PgConnection,
    workspace: WorkspaceId,
    flow: &str,
) -> Result<(), OneError> {
    sqlx::query(
        "UPDATE p_deploy_flow.steps SET state = 'pending', error = NULL, finished_at = NULL
          WHERE flow_id = $1 AND state NOT IN ('done', 'reused', 'skipped')
            AND EXISTS (SELECT 1 FROM p_deploy_flow.flows f WHERE f.id = $1 AND f.workspace_id = $2)",
    )
    .bind(flow)
    .bind(workspace.to_string())
    .execute(&mut *tx)
    .await
    .map_err(pg)?;
    Ok(())
}

/// What a create (or a retry) writes on its flow.
pub(crate) struct Start<'a> {
    /// The principal the program acts as (a bounded run on the creator's behalf).
    pub(crate) principal: &'a Principal,
    /// The credential whose end stops the program, if any.
    pub(crate) credential: Option<&'a Value>,
    pub(crate) run: i32,
    /// The statuses the flow may be in (`planned` for a create, `failed` for a retry).
    pub(crate) from: &'a str,
}

/// Marks the flow `applying` as `start.principal`; `false` when the flow is no longer in
/// `start.from` (another create took it), and nothing is written.
pub(crate) async fn start(
    tx: &mut PgConnection,
    workspace: WorkspaceId,
    id: &str,
    start: &Start<'_>,
) -> Result<bool, OneError> {
    let principal = serde_json::to_value(start.principal).map_err(OneError::internal)?;
    let done = sqlx::query(
        "UPDATE p_deploy_flow.flows
            SET status = 'applying', principal = $2, run = $3, credential = $4,
                result = NULL, diagnosis = NULL, finished_at = NULL, updated_at = now()
          WHERE id = $1 AND status = $5 AND workspace_id = $6",
    )
    .bind(id)
    .bind(principal)
    .bind(start.run)
    .bind(start.credential)
    .bind(start.from)
    .bind(workspace.to_string())
    .execute(&mut *tx)
    .await
    .map_err(pg)?;
    Ok(done.rows_affected() == 1)
}

/// Records the program a create started.
pub(crate) async fn set_program(
    tx: &mut PgConnection,
    workspace: WorkspaceId,
    id: &str,
    program: &str,
) -> Result<(), OneError> {
    sqlx::query(
        "UPDATE p_deploy_flow.flows SET program_id = $2, updated_at = now()
          WHERE id = $1 AND workspace_id = $3",
    )
    .bind(id)
    .bind(program)
    .bind(workspace.to_string())
    .execute(&mut *tx)
    .await
    .map_err(pg)?;
    Ok(())
}

/// What a live idempotency key answers.
#[derive(Debug, Clone)]
pub(crate) struct KeyRow {
    /// The flow its create or retry started.
    pub(crate) flow: String,
    /// That flow's status now.
    pub(crate) status: String,
    /// The hash of the request it was sent with.
    pub(crate) request_hash: String,
}

/// The flow a live idempotency key of `caller` in the workspace answers: a key is its caller's
/// own.
pub(crate) async fn by_idempotency_key(
    conn: &mut PgConnection,
    workspace: WorkspaceId,
    caller: &str,
    key: &str,
) -> Result<Option<KeyRow>, OneError> {
    sqlx::query(
        "SELECT k.flow_id, f.status, k.request_hash
           FROM p_deploy_flow.idempotency_keys k
           JOIN p_deploy_flow.flows f ON f.id = k.flow_id AND f.workspace_id = k.workspace_id
          WHERE k.workspace_id = $1 AND k.caller = $2 AND k.key = $3
            AND k.created_at > now() - make_interval(days => $4)",
    )
    .bind(workspace.to_string())
    .bind(caller)
    .bind(key)
    .bind(KEEP_KEY_DAYS)
    .fetch_optional(&mut *conn)
    .await
    .map_err(pg)?
    .map(|r| {
        Ok(KeyRow {
            flow: r.try_get("flow_id").map_err(pg)?,
            status: r.try_get("status").map_err(pg)?,
            request_hash: r.try_get("request_hash").map_err(pg)?,
        })
    })
    .transpose()
}

/// Claims `caller`'s idempotency key for the flow a create or a retry starts, first in its
/// transaction; `false` when a live key of theirs holds it (a concurrent call won: roll back and
/// answer [`by_idempotency_key`]'s flow). A dead key of the same name goes first.
pub(crate) async fn claim_idempotency_key(
    tx: &mut PgConnection,
    workspace: WorkspaceId,
    key: &str,
    flow: &str,
    request_hash: &str,
    caller: &str,
) -> Result<bool, OneError> {
    sqlx::query(
        "DELETE FROM p_deploy_flow.idempotency_keys
          WHERE workspace_id = $1 AND caller = $2 AND key = $3
            AND created_at <= now() - make_interval(days => $4)",
    )
    .bind(workspace.to_string())
    .bind(caller)
    .bind(key)
    .bind(KEEP_KEY_DAYS)
    .execute(&mut *tx)
    .await
    .map_err(pg)?;
    let done = sqlx::query(
        "INSERT INTO p_deploy_flow.idempotency_keys
             (workspace_id, key, flow_id, request_hash, caller)
         VALUES ($1, $2, $3, $4, $5) ON CONFLICT (workspace_id, caller, key) DO NOTHING",
    )
    .bind(workspace.to_string())
    .bind(key)
    .bind(flow)
    .bind(request_hash)
    .bind(caller)
    .execute(&mut *tx)
    .await
    .map_err(pg)?;
    Ok(done.rows_affected() == 1)
}

/// Ends a flow (`succeeded`, `failed` or `canceled`) with its result; its pending values go.
pub(crate) async fn finish(
    tx: &mut PgConnection,
    workspace: WorkspaceId,
    id: &str,
    status: &str,
    result: Option<&Value>,
) -> Result<(), OneError> {
    sqlx::query(
        "UPDATE p_deploy_flow.flows
            SET status = $3, result = COALESCE($4, result), finished_at = now(), updated_at = now()
          WHERE workspace_id = $1 AND id = $2",
    )
    .bind(workspace.to_string())
    .bind(id)
    .bind(status)
    .bind(result)
    .execute(&mut *tx)
    .await
    .map_err(pg)?;
    delete_pending(tx, workspace, id, None).await
}

/// Records why a flow's deploy failed and what to do next.
pub(crate) async fn set_diagnosis(
    tx: &mut PgConnection,
    workspace: WorkspaceId,
    id: &str,
    diagnosis: &Value,
) -> Result<(), OneError> {
    sqlx::query(
        "UPDATE p_deploy_flow.flows SET diagnosis = $3, updated_at = now()
          WHERE workspace_id = $1 AND id = $2",
    )
    .bind(workspace.to_string())
    .bind(id)
    .bind(diagnosis)
    .execute(&mut *tx)
    .await
    .map_err(pg)?;
    Ok(())
}
