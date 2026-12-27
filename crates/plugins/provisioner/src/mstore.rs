//! The machines v0 tables (`p_provisioner.machines`, `machine_jobs`, `provider_ops`, `machine_events`,
//! `batches`, `machine_destroy_audit`, `config_managed`; spec 015 decision 17). Every query is scoped
//! by `caller`; nothing here stores the enrollment token.

use std::collections::BTreeMap;
use std::str::FromStr as _;

use ever_one_platform_api::provisioner::{
    Event, IdentityView, Isolation, MachineState, MachineView, Mode, QuotaUsage, TailnetView,
    VolumeView,
};
use rust_decimal::Decimal;
use serde_json::{Value, json};
use sqlx::{PgConnection, Row as _};
use time::OffsetDateTime;

/// A machine row (the `MachineView` plus Ever One's own columns).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MachineRow {
    pub(crate) machine_id: String,
    pub(crate) caller: String,
    pub(crate) tenant_id: String,
    pub(crate) client_id: Option<String>,
    pub(crate) instance_id: String,
    pub(crate) labels: BTreeMap<String, Option<String>>,
    pub(crate) managed: bool,
    pub(crate) mode: Mode,
    pub(crate) target_id: String,
    pub(crate) backend: String,
    pub(crate) isolation: Isolation,
    pub(crate) size_class: String,
    pub(crate) vcpu: u32,
    pub(crate) disk_gb: u32,
    pub(crate) image_channel: String,
    pub(crate) image_version: Option<String>,
    pub(crate) provider_server_id: Option<String>,
    pub(crate) location: Option<String>,
    pub(crate) size_name: Option<String>,
    pub(crate) ipv4: Option<String>,
    pub(crate) state: MachineState,
    pub(crate) group_id: Option<String>,
    pub(crate) batch_id: Option<String>,
    pub(crate) identity_issued: bool,
    pub(crate) est_cost_eur_hour: Option<Decimal>,
    pub(crate) created_at: OffsetDateTime,
    pub(crate) last_running_at: Option<OffsetDateTime>,
    /// When it first ran: from then on it may hold a client workspace.
    pub(crate) reached_running_at: Option<OffsetDateTime>,
    /// When its last running period began (spec 019 decision 9: an export opened at or after it
    /// covers what the machine wrote).
    pub(crate) running_since: Option<OffsetDateTime>,
    /// The tailnet device (spec 018 decision 6).
    pub(crate) tailnet_device_id: Option<String>,
    pub(crate) tailnet_ip: Option<String>,
    pub(crate) tailnet_tags: Vec<String>,
    /// The current certificate (decision 2).
    pub(crate) identity_serial: Option<String>,
    pub(crate) identity_expires_at: Option<OffsetDateTime>,
    /// The Idempotency-Key the identity was issued under (decision 3).
    pub(crate) identity_idem_key: Option<String>,
    /// `machine.ready` (decision 6).
    pub(crate) ready_at: Option<OffsetDateTime>,
    /// The data volume (kept on hibernation, decision 8).
    pub(crate) volume_provider_id: Option<String>,
    /// The hibernated machine this one resumed (decision 9).
    pub(crate) predecessor_machine_id: Option<String>,
}

pub(crate) fn state_str(state: MachineState) -> &'static str {
    match state {
        MachineState::Creating => "creating",
        MachineState::Running => "running",
        MachineState::Stopped => "stopped",
        MachineState::Hibernated => "hibernated",
        MachineState::Deleted => "deleted",
        MachineState::Quarantined => "quarantined",
        MachineState::Failed => "failed",
    }
}

pub(crate) fn state_of(s: &str) -> MachineState {
    match s {
        "creating" => MachineState::Creating,
        "running" => MachineState::Running,
        "stopped" => MachineState::Stopped,
        "hibernated" => MachineState::Hibernated,
        "deleted" => MachineState::Deleted,
        "quarantined" => MachineState::Quarantined,
        _ => MachineState::Failed,
    }
}

fn mode_of(s: &str) -> Mode {
    match s {
        "trial" => Mode::Trial,
        "eval" => Mode::Eval,
        _ => Mode::Production,
    }
}

impl MachineRow {
    /// The API view (PS §2A.3 `MachineView`).
    pub(crate) fn view(&self) -> MachineView {
        MachineView {
            machine_id: self.machine_id.clone(),
            instance_id: self.instance_id.clone(),
            tenant_id: self.tenant_id.clone(),
            client_id: self.client_id.clone(),
            labels: self.labels.clone(),
            managed: self.managed,
            mode: self.mode,
            target_id: self.target_id.clone(),
            backend: self.backend.clone(),
            isolation: self.isolation,
            provider_server_id: self.provider_server_id.clone(),
            location: self.location.clone(),
            size_name: self.size_name.clone(),
            image_version: self.image_version.clone(),
            state: self.state,
            tailnet: TailnetView {
                device_id: self.tailnet_device_id.clone(),
                ip: self.tailnet_ip.clone(),
                tags: self.tailnet_tags.clone(),
            },
            volume: VolumeView {
                id: self.volume_provider_id.clone(),
                size_gb: self.disk_gb,
            },
            identity: IdentityView {
                serial: self.identity_serial.clone(),
                expires_at: self.identity_expires_at,
            },
            created_at: self.created_at,
            est_cost_eur_hour: self.est_cost_eur_hour,
        }
    }
}

const COLUMNS: &str = "machine_id, caller, tenant_id, client_id, instance_id, labels, managed, mode, target_id,
    backend, isolation, size_class, vcpu, disk_gb, image_channel, image_version, provider_server_id, location,
    size_name, ipv4, state, group_id, batch_id, identity_issued, est_cost_eur_hour::text AS cost, created_at,
    last_running_at, reached_running_at, running_since, tailnet_device_id, tailnet_ip, tailnet_tags, identity_serial,
    identity_expires_at, identity_idem_key, ready_at, volume_provider_id, predecessor_machine_id";

fn row_of(row: &sqlx::postgres::PgRow) -> sqlx::Result<MachineRow> {
    let labels: Value = row.try_get("labels")?;
    let cost: Option<String> = row.try_get("cost")?;
    Ok(MachineRow {
        machine_id: row.try_get("machine_id")?,
        caller: row.try_get("caller")?,
        tenant_id: row.try_get("tenant_id")?,
        client_id: row.try_get("client_id")?,
        instance_id: row.try_get("instance_id")?,
        labels: serde_json::from_value(labels).unwrap_or_default(),
        managed: row.try_get("managed")?,
        mode: mode_of(row.try_get::<String, _>("mode")?.as_str()),
        target_id: row.try_get("target_id")?,
        backend: row.try_get("backend")?,
        isolation: if row.try_get::<String, _>("isolation")? == "sandbox" {
            Isolation::Sandbox
        } else {
            Isolation::Vm
        },
        size_class: row.try_get("size_class")?,
        vcpu: u32::try_from(row.try_get::<i32, _>("vcpu")?).unwrap_or_default(),
        disk_gb: u32::try_from(row.try_get::<i32, _>("disk_gb")?).unwrap_or_default(),
        image_channel: row.try_get("image_channel")?,
        image_version: row.try_get("image_version")?,
        provider_server_id: row.try_get("provider_server_id")?,
        location: row.try_get("location")?,
        size_name: row.try_get("size_name")?,
        ipv4: row.try_get("ipv4")?,
        state: state_of(row.try_get::<String, _>("state")?.as_str()),
        group_id: row.try_get("group_id")?,
        batch_id: row.try_get("batch_id")?,
        identity_issued: row.try_get("identity_issued")?,
        est_cost_eur_hour: cost.and_then(|c| Decimal::from_str(&c).ok()),
        created_at: row.try_get("created_at")?,
        last_running_at: row.try_get("last_running_at")?,
        reached_running_at: row.try_get("reached_running_at")?,
        running_since: row.try_get("running_since")?,
        tailnet_device_id: row.try_get("tailnet_device_id")?,
        tailnet_ip: row.try_get("tailnet_ip")?,
        tailnet_tags: row.try_get("tailnet_tags")?,
        identity_serial: row.try_get("identity_serial")?,
        identity_expires_at: row.try_get("identity_expires_at")?,
        identity_idem_key: row.try_get("identity_idem_key")?,
        ready_at: row.try_get("ready_at")?,
        volume_provider_id: row.try_get("volume_provider_id")?,
        predecessor_machine_id: row.try_get("predecessor_machine_id")?,
    })
}

fn to_i32(v: u32) -> i32 {
    i32::try_from(v).unwrap_or(i32::MAX)
}

/// Inserts a new machine row.
pub(crate) async fn insert_machine(conn: &mut PgConnection, m: &MachineRow) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO p_provisioner.machines (machine_id, caller, tenant_id, client_id, instance_id, labels, managed,
             mode, target_id, backend, isolation, size_class, vcpu, disk_gb, image_channel, image_version, state,
             group_id, batch_id, est_cost_eur_hour, volume_provider_id, predecessor_machine_id, location)
         VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15,$16,$17,$18,$19,$20::numeric,$21,$22,$23)",
    )
    .bind(&m.machine_id)
    .bind(&m.caller)
    .bind(&m.tenant_id)
    .bind(&m.client_id)
    .bind(&m.instance_id)
    .bind(json!(m.labels))
    .bind(m.managed)
    .bind(m.mode.as_str())
    .bind(&m.target_id)
    .bind(&m.backend)
    .bind(m.isolation.as_str())
    .bind(&m.size_class)
    .bind(to_i32(m.vcpu))
    .bind(to_i32(m.disk_gb))
    .bind(&m.image_channel)
    .bind(&m.image_version)
    .bind(state_str(m.state))
    .bind(&m.group_id)
    .bind(&m.batch_id)
    .bind(m.est_cost_eur_hour.map(|d| d.to_string()))
    .bind(&m.volume_provider_id)
    .bind(&m.predecessor_machine_id)
    .bind(&m.location)
    .execute(conn)
    .await
    .map(|_| ())
}

/// One of the caller's machines.
pub(crate) async fn machine(
    conn: &mut PgConnection,
    caller: &str,
    id: &str,
) -> sqlx::Result<Option<MachineRow>> {
    let sql = format!(
        "SELECT {COLUMNS} FROM p_provisioner.machines WHERE caller = $1 AND machine_id = $2"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(caller)
        .bind(id)
        .fetch_optional(conn)
        .await?;
    row.as_ref().map(row_of).transpose()
}

/// A machine by id, whoever's (the driver's own reads).
pub(crate) async fn machine_any(
    conn: &mut PgConnection,
    id: &str,
) -> sqlx::Result<Option<MachineRow>> {
    let sql = format!("SELECT {COLUMNS} FROM p_provisioner.machines WHERE machine_id = $1");
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .fetch_optional(conn)
        .await?;
    row.as_ref().map(row_of).transpose()
}

/// Filters of `GET /v1/machines`.
#[derive(Debug, Default, Clone, serde::Deserialize)]
pub(crate) struct MachineFilter {
    pub(crate) instance_id: Option<String>,
    pub(crate) tenant_id: Option<String>,
    pub(crate) client_id: Option<String>,
    pub(crate) group_id: Option<String>,
    pub(crate) label: Option<String>,
    pub(crate) state: Option<MachineState>,
    pub(crate) target_id: Option<String>,
}

/// The caller's machines matching `f`, newest first (at most 500).
pub(crate) async fn machines(
    conn: &mut PgConnection,
    caller: &str,
    f: &MachineFilter,
) -> sqlx::Result<Vec<MachineRow>> {
    let sql = format!(
        "SELECT {COLUMNS} FROM p_provisioner.machines
          WHERE caller = $1
            AND ($2::text IS NULL OR instance_id = $2) AND ($3::text IS NULL OR tenant_id = $3)
            AND ($4::text IS NULL OR client_id = $4) AND ($5::text IS NULL OR group_id = $5)
            AND ($6::text IS NULL OR state = $6) AND ($7::text IS NULL OR target_id = $7)
            AND ($8::text IS NULL OR labels ->> $8 = $9)
          ORDER BY created_at DESC, machine_id LIMIT 500"
    );
    let (label_key, label_value) = f
        .label
        .as_deref()
        .and_then(|l| l.split_once(':'))
        .map_or((None, None), |(k, v)| {
            (Some(k.to_owned()), Some(v.to_owned()))
        });
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(caller)
        .bind(&f.instance_id)
        .bind(&f.tenant_id)
        .bind(&f.client_id)
        .bind(&f.group_id)
        .bind(f.state.map(state_str))
        .bind(&f.target_id)
        .bind(label_key)
        .bind(label_value)
        .fetch_all(conn)
        .await?;
    rows.iter().map(row_of).collect()
}

/// What a backend step learned about the machine.
#[derive(Debug, Default, Clone)]
pub(crate) struct Learned {
    pub(crate) volume_provider_id: Option<String>,
    pub(crate) provider_server_id: Option<String>,
    pub(crate) location: Option<String>,
    pub(crate) size_name: Option<String>,
    pub(crate) ipv4: Option<String>,
    pub(crate) image_version: Option<String>,
}

/// The machines whose time is not accrued yet, with the window to accrue: from the last accrual
/// (or creation) to now, or to the change that ended a deleted or failed machine (decision 15).
pub(crate) async fn accruable(
    conn: &mut PgConnection,
    targets: &[String],
) -> sqlx::Result<Vec<(MachineRow, OffsetDateTime, OffsetDateTime)>> {
    let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS}, coalesce(accrued_until, created_at) AS acc_from,
                CASE WHEN state IN ('deleted', 'failed') THEN updated_at ELSE now() END AS acc_until
           FROM p_provisioner.machines
          WHERE target_id = ANY($1)
            AND (state NOT IN ('deleted', 'failed') OR coalesce(accrued_until, created_at) < updated_at)
          ORDER BY coalesce(accrued_until, created_at), machine_id LIMIT 5000"
    )))
    .bind(targets)
    .fetch_all(conn)
    .await?;
    rows.iter()
        .map(|r| Ok((row_of(r)?, r.try_get("acc_from")?, r.try_get("acc_until")?)))
        .collect()
}

/// The installation's callers' machines on one target (the reconciler's rows).
pub(crate) async fn machines_on_target(
    conn: &mut PgConnection,
    target: &str,
    callers: &[String],
) -> sqlx::Result<Vec<MachineRow>> {
    let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM p_provisioner.machines WHERE target_id = $1 AND caller = ANY($2)
           AND (state <> 'deleted' OR updated_at > now() - interval '1 day')"
    )))
    .bind(target)
    .bind(callers)
    .fetch_all(conn)
    .await?;
    rows.iter().map(row_of).collect()
}

/// Records what the backend answered.
pub(crate) async fn learn(conn: &mut PgConnection, id: &str, l: &Learned) -> sqlx::Result<()> {
    sqlx::query(
        "UPDATE p_provisioner.machines SET provider_server_id = coalesce($2, provider_server_id),
             location = coalesce($3, location), size_name = coalesce($4, size_name), ipv4 = coalesce($5, ipv4),
             image_version = coalesce($6, image_version),
             volume_provider_id = coalesce($7, volume_provider_id), updated_at = now()
          WHERE machine_id = $1",
    )
    .bind(id)
    .bind(&l.provider_server_id)
    .bind(&l.location)
    .bind(&l.size_name)
    .bind(&l.ipv4)
    .bind(&l.image_version)
    .bind(&l.volume_provider_id)
    .execute(conn)
    .await
    .map(|_| ())
}

/// Moves a machine to `state`: stamps `last_running_at` when it leaves `running`,
/// `running_since` when it enters it, and `reached_running_at` the first time it runs.
pub(crate) async fn set_state(
    conn: &mut PgConnection,
    id: &str,
    state: MachineState,
) -> sqlx::Result<()> {
    sqlx::query(
        "UPDATE p_provisioner.machines
            SET last_running_at = CASE WHEN state = 'running' AND $2 <> 'running' THEN now() ELSE last_running_at END,
                running_since = CASE WHEN state <> 'running' AND $2 = 'running' THEN now() ELSE running_since END,
                reached_running_at = CASE WHEN $2 = 'running' THEN coalesce(reached_running_at, now())
                                          ELSE reached_running_at END,
                state = $2, updated_at = now()
          WHERE machine_id = $1",
    )
    .bind(id)
    .bind(state_str(state))
    .execute(conn)
    .await
    .map(|_| ())
}

/// The tenant's use (PS §9.2): non-deleted machines (failed ones whose resources are gone excluded),
/// machines creating or running and their vCPU, and provisioning jobs in flight.
pub(crate) async fn usage(
    conn: &mut PgConnection,
    caller: &str,
    tenant: &str,
) -> sqlx::Result<QuotaUsage> {
    let row = sqlx::query(
        "SELECT count(*) FILTER (WHERE state NOT IN ('deleted', 'failed')) AS machines,
                count(*) FILTER (WHERE state IN ('creating', 'running')) AS running,
                coalesce(sum(vcpu) FILTER (WHERE state IN ('creating', 'running')), 0) AS vcpu,
                (SELECT count(*) FROM p_provisioner.machine_jobs j
                  WHERE j.caller = $1 AND j.tenant_id = $2 AND j.kind = 'machine.provision' AND j.state = 'running') AS provisioning
           FROM p_provisioner.machines WHERE caller = $1 AND tenant_id = $2",
    )
    .bind(caller)
    .bind(tenant)
    .fetch_one(conn)
    .await?;
    let n = |name: &str| -> sqlx::Result<u32> {
        Ok(u32::try_from(row.try_get::<i64, _>(name)?).unwrap_or(u32::MAX))
    };
    Ok(QuotaUsage {
        machines: n("machines")?,
        running: n("running")?,
        vcpu: n("vcpu")?,
        provisioning: n("provisioning")?,
    })
}

/// Every caller's non-deleted machines (the installation cap).
pub(crate) async fn total_machines(conn: &mut PgConnection) -> sqlx::Result<u32> {
    let n: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM p_provisioner.machines WHERE state NOT IN ('deleted', 'failed')",
    )
    .fetch_one(conn)
    .await?;
    Ok(u32::try_from(n).unwrap_or(u32::MAX))
}

/// Per target: machines, running machines and their vCPU (PS §2C step 2 limits).
pub(crate) async fn per_target(
    conn: &mut PgConnection,
) -> sqlx::Result<BTreeMap<String, (u32, u32, u32)>> {
    let rows = sqlx::query(
        "SELECT target_id, count(*) FILTER (WHERE state NOT IN ('deleted', 'failed')) AS machines,
                count(*) FILTER (WHERE state IN ('creating', 'running')) AS running,
                coalesce(sum(vcpu) FILTER (WHERE state IN ('creating', 'running')), 0) AS vcpu
           FROM p_provisioner.machines GROUP BY target_id",
    )
    .fetch_all(conn)
    .await?;
    let mut out = BTreeMap::new();
    for r in rows {
        let n = |name: &str| -> sqlx::Result<u32> {
            Ok(u32::try_from(r.try_get::<i64, _>(name)?).unwrap_or(u32::MAX))
        };
        out.insert(
            r.try_get("target_id")?,
            (n("machines")?, n("running")?, n("vcpu")?),
        );
    }
    Ok(out)
}

/// A job row.
#[derive(Debug, Clone)]
pub(crate) struct JobRow {
    pub(crate) pjob_id: String,
    pub(crate) caller: String,
    pub(crate) tenant_id: String,
    pub(crate) kind: String,
    pub(crate) machine_id: Option<String>,
    pub(crate) state: String,
    pub(crate) steps: Value,
    pub(crate) last_error: Option<String>,
}

/// Inserts a running job, leased for 2 minutes.
pub(crate) async fn insert_job(conn: &mut PgConnection, j: &JobRow) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO p_provisioner.machine_jobs (pjob_id, caller, tenant_id, kind, machine_id, state, lease_until)
         VALUES ($1, $2, $3, $4, $5, 'running', now() + interval '2 minutes')",
    )
    .bind(&j.pjob_id)
    .bind(&j.caller)
    .bind(&j.tenant_id)
    .bind(&j.kind)
    .bind(&j.machine_id)
    .execute(conn)
    .await
    .map(|_| ())
}

fn job_of(row: &sqlx::postgres::PgRow) -> sqlx::Result<JobRow> {
    Ok(JobRow {
        pjob_id: row.try_get("pjob_id")?,
        caller: row.try_get("caller")?,
        tenant_id: row.try_get("tenant_id")?,
        kind: row.try_get("kind")?,
        machine_id: row.try_get("machine_id")?,
        state: row.try_get("state")?,
        steps: row.try_get("steps")?,
        last_error: row.try_get("last_error")?,
    })
}

/// One of the caller's jobs.
pub(crate) async fn job(
    conn: &mut PgConnection,
    caller: &str,
    id: &str,
) -> sqlx::Result<Option<JobRow>> {
    let row =
        sqlx::query("SELECT * FROM p_provisioner.machine_jobs WHERE caller = $1 AND pjob_id = $2")
            .bind(caller)
            .bind(id)
            .fetch_optional(conn)
            .await?;
    row.as_ref().map(job_of).transpose()
}

/// The machine's running job, if any (one lifecycle job per machine, PS §7.2).
pub(crate) async fn running_job(
    conn: &mut PgConnection,
    machine_id: &str,
) -> sqlx::Result<Option<String>> {
    sqlx::query_scalar("SELECT pjob_id FROM p_provisioner.machine_jobs WHERE machine_id = $1 AND state = 'running' LIMIT 1")
        .bind(machine_id)
        .fetch_optional(conn)
        .await
}

/// Appends one step and renews the lease.
pub(crate) async fn step(
    conn: &mut PgConnection,
    pjob: &str,
    step: &str,
    state: &str,
    error: Option<&str>,
) -> sqlx::Result<()> {
    sqlx::query(
        "UPDATE p_provisioner.machine_jobs
            SET steps = steps || jsonb_build_array(jsonb_build_object('step', $2::text, 'state', $3::text, 'attempts', 1,
                    'last_error', $4::text, 'at', now())),
                lease_until = now() + interval '2 minutes', updated_at = now()
          WHERE pjob_id = $1",
    )
    .bind(pjob)
    .bind(step)
    .bind(state)
    .bind(error)
    .execute(conn)
    .await
    .map(|_| ())
}

/// Ends a job.
pub(crate) async fn finish_job(
    conn: &mut PgConnection,
    pjob: &str,
    state: &str,
    error: Option<&str>,
) -> sqlx::Result<()> {
    sqlx::query(
        "UPDATE p_provisioner.machine_jobs SET state = $2, last_error = $3, lease_until = NULL, updated_at = now()
          WHERE pjob_id = $1",
    )
    .bind(pjob)
    .bind(state)
    .bind(error)
    .execute(conn)
    .await
    .map(|_| ())
}

/// Claims the running jobs of `callers` whose lease ran out (a process that died, spec 015
/// decision 18). An installation recovers only its own callers' jobs on its own targets.
pub(crate) async fn claim_orphans(
    conn: &mut PgConnection,
    callers: &[String],
    targets: &[String],
) -> sqlx::Result<Vec<JobRow>> {
    let rows = sqlx::query(
        "UPDATE p_provisioner.machine_jobs SET lease_until = now() + interval '2 minutes', updated_at = now()
          WHERE state = 'running' AND (lease_until IS NULL OR lease_until < now()) AND caller = ANY($1)
            AND (machine_id IS NULL OR machine_id IN (
                 SELECT machine_id FROM p_provisioner.machines WHERE target_id = ANY($2)))
          RETURNING *",
    )
    .bind(callers)
    .bind(targets)
    .fetch_all(conn)
    .await?;
    rows.iter().map(job_of).collect()
}

/// Whether a job recorded `step` as done.
pub(crate) fn step_done(steps: &Value, step: &str) -> bool {
    steps
        .as_array()
        .is_some_and(|a| a.iter().any(|s| s["step"] == step && s["state"] == "done"))
}

/// Writes the PS §3.3 row before a backend call (an existing row with another hash is a mismatch).
pub(crate) async fn op_begin(
    conn: &mut PgConnection,
    key: &str,
    pjob: &str,
    step: &str,
    backend: &str,
    target: &str,
    request_hash: &str,
) -> sqlx::Result<bool> {
    let existing: Option<String> = sqlx::query_scalar(
        "SELECT request_hash FROM p_provisioner.provider_ops WHERE idem_key = $1",
    )
    .bind(key)
    .fetch_optional(&mut *conn)
    .await?;
    if let Some(hash) = existing {
        return Ok(hash == request_hash);
    }
    sqlx::query(
        "INSERT INTO p_provisioner.provider_ops (idem_key, pjob_id, step, backend, target_id, request_hash, status)
         VALUES ($1, $2, $3, $4, $5, $6, 'started') ON CONFLICT DO NOTHING",
    )
    .bind(key)
    .bind(pjob)
    .bind(step)
    .bind(backend)
    .bind(target)
    .bind(request_hash)
    .execute(conn)
    .await?;
    Ok(true)
}

/// Updates the PS §3.3 row after a backend call.
pub(crate) async fn op_end(
    conn: &mut PgConnection,
    key: &str,
    status: &str,
    resource: Option<&str>,
) -> sqlx::Result<()> {
    sqlx::query("UPDATE p_provisioner.provider_ops SET status = $2, resource_id = coalesce($3, resource_id), updated_at = now() WHERE idem_key = $1")
        .bind(key)
        .bind(status)
        .bind(resource)
        .execute(conn)
        .await
        .map(|_| ())
}

/// Appends an event (PS §2A.4 envelope) for the machine.
pub(crate) async fn event(
    conn: &mut PgConnection,
    kind: &str,
    m: &MachineRow,
    pjob: Option<&str>,
    data: Value,
) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO p_provisioner.machine_events (id, caller, kind, machine_id, instance_id, tenant_id, client_id,
             target_id, pjob_id, batch_id, labels, data)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12)",
    )
    .bind(crate::mint("evt"))
    .bind(&m.caller)
    .bind(kind)
    .bind(&m.machine_id)
    .bind(&m.instance_id)
    .bind(&m.tenant_id)
    .bind(&m.client_id)
    .bind(&m.target_id)
    .bind(pjob)
    .bind(&m.batch_id)
    .bind(json!(m.labels))
    .bind(data)
    .execute(conn)
    .await
    .map(|_| ())
}

/// An events cursor: the writing transaction and the sequence number of the last event read
/// (`<xid>-<seq>` on the wire; `0` is the start).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct EventCursor {
    pub(crate) xid: String,
    pub(crate) seq: i64,
}

impl EventCursor {
    /// The start of the stream.
    pub(crate) fn start() -> Self {
        Self {
            xid: "0".to_owned(),
            seq: 0,
        }
    }

    /// `0`, or `<xid>-<seq>` with two non-negative integers.
    pub(crate) fn parse(text: &str) -> Option<Self> {
        if text.is_empty() || text == "0" {
            return Some(Self::start());
        }
        let (xid, seq) = text.split_once('-')?;
        let xid_ok = !xid.is_empty() && xid.len() <= 20 && xid.bytes().all(|b| b.is_ascii_digit());
        let seq = seq.parse::<i64>().ok().filter(|n| *n >= 0)?;
        xid_ok.then(|| Self {
            xid: xid.to_owned(),
            seq,
        })
    }
}

impl std::fmt::Display for EventCursor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.xid == "0" && self.seq == 0 {
            f.write_str("0")
        } else {
            write!(f, "{}-{}", self.xid, self.seq)
        }
    }
}

/// The caller's events after `after`, in `(xid, seq)` order (at most 500), and the next cursor.
/// Only events whose writing transaction is below this snapshot's `xmin` are read, so no event can
/// later commit behind the cursor (the outbox's rule): a long transaction delays events, never
/// loses them.
pub(crate) async fn events(
    conn: &mut PgConnection,
    caller: &str,
    after: &EventCursor,
) -> sqlx::Result<(Vec<Event>, EventCursor)> {
    let rows = sqlx::query(
        "SELECT xid::text AS xid_text, seq, id, kind, at, machine_id, instance_id, tenant_id, client_id, target_id,
                pjob_id, batch_id, labels, data
           FROM p_provisioner.machine_events
          WHERE caller = $1 AND xid >= $2::xid8 AND (xid, seq) > ($2::xid8, $3)
            AND xid < pg_snapshot_xmin(pg_current_snapshot())
          ORDER BY machine_events.xid, machine_events.seq LIMIT 500",
    )
    .bind(caller)
    .bind(&after.xid)
    .bind(after.seq)
    .fetch_all(conn)
    .await?;
    let mut cursor = after.clone();
    let mut out = Vec::with_capacity(rows.len());
    for r in rows {
        cursor = EventCursor {
            xid: r.try_get("xid_text")?,
            seq: r.try_get("seq")?,
        };
        let labels: Value = r.try_get("labels")?;
        out.push(Event {
            id: r.try_get("id")?,
            kind: r.try_get("kind")?,
            at: r.try_get("at")?,
            machine_id: r.try_get("machine_id")?,
            instance_id: r.try_get("instance_id")?,
            tenant_id: r.try_get("tenant_id")?,
            client_id: r.try_get("client_id")?,
            target_id: r.try_get("target_id")?,
            pjob_id: r.try_get("pjob_id")?,
            batch_id: r.try_get("batch_id")?,
            labels: serde_json::from_value(labels).unwrap_or_default(),
            data: r.try_get("data")?,
        });
    }
    Ok((out, cursor))
}

/// `(machine_id, caller)` of a machine that holds the instance id: any machine of another caller
/// (an instance id is one caller's for good, spec 018 decision 25), or one of this caller's that is
/// neither deleted nor failed (one machine per instance).
pub(crate) async fn instance_busy(
    conn: &mut PgConnection,
    caller: &str,
    instance: &str,
) -> sqlx::Result<Option<(String, String)>> {
    sqlx::query_as(
        "SELECT machine_id, caller FROM p_provisioner.machines
          WHERE instance_id = $2 AND (caller <> $1 OR state NOT IN ('deleted', 'failed'))
          ORDER BY (caller <> $1) DESC LIMIT 1",
    )
    .bind(caller)
    .bind(instance)
    .fetch_optional(conn)
    .await
}

/// Renews a running job's lease (the driver's heartbeat while a step waits on a backend).
pub(crate) async fn renew_lease(conn: &mut PgConnection, pjob: &str) -> sqlx::Result<()> {
    sqlx::query(
        "UPDATE p_provisioner.machine_jobs SET lease_until = now() + interval '2 minutes'
          WHERE pjob_id = $1 AND state = 'running'",
    )
    .bind(pjob)
    .execute(conn)
    .await
    .map(|_| ())
}

/// Inserts a batch.
pub(crate) async fn insert_batch(
    conn: &mut PgConnection,
    caller: &str,
    batch: &str,
    group: &str,
    mode: &str,
) -> sqlx::Result<()> {
    sqlx::query("INSERT INTO p_provisioner.batches (batch_id, caller, group_id, mode) VALUES ($1, $2, $3, $4)")
        .bind(batch)
        .bind(caller)
        .bind(group)
        .bind(mode)
        .execute(conn)
        .await
        .map(|_| ())
}

/// A batch's group and mode, if it is the caller's.
pub(crate) async fn batch(
    conn: &mut PgConnection,
    caller: &str,
    batch: &str,
) -> sqlx::Result<Option<(String, String)>> {
    let row = sqlx::query(
        "SELECT group_id, mode FROM p_provisioner.batches WHERE caller = $1 AND batch_id = $2",
    )
    .bind(caller)
    .bind(batch)
    .fetch_optional(conn)
    .await?;
    row.map(|r| Ok((r.try_get("group_id")?, r.try_get("mode")?)))
        .transpose()
}

/// The machines of a batch, in creation order.
pub(crate) async fn batch_members(
    conn: &mut PgConnection,
    caller: &str,
    batch: &str,
) -> sqlx::Result<Vec<MachineRow>> {
    let sql = format!(
        "SELECT {COLUMNS} FROM p_provisioner.machines WHERE caller = $1 AND batch_id = $2 ORDER BY created_at, machine_id"
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(caller)
        .bind(batch)
        .fetch_all(conn)
        .await?;
    rows.iter().map(row_of).collect()
}

/// A machine's latest `machine.provision` job.
pub(crate) async fn provision_job(
    conn: &mut PgConnection,
    machine_id: &str,
) -> sqlx::Result<Option<JobRow>> {
    let row = sqlx::query(
        "SELECT * FROM p_provisioner.machine_jobs WHERE machine_id = $1 AND kind = 'machine.provision'
          ORDER BY created_at DESC LIMIT 1",
    )
    .bind(machine_id)
    .fetch_optional(conn)
    .await?;
    row.as_ref().map(job_of).transpose()
}

/// Moves a batch member to `running` unless its `all_or_nothing` batch already lost a member. The
/// batch row's lock orders this against [`batch_members_locked`], so no member turns `running`
/// unseen by an abort that is compensating the others.
///
/// The member's provisioning job `pjob` ends in the same transaction, with its step and the
/// `machine.running` event (`running`). An abort leaves a running member that has a job of its own
/// to that job. A provisioning job that was still running after this commit (and then only ended)
/// would never look at the abort again, so the member stayed `running` in a failed batch.
pub(crate) async fn run_member(
    conn: &mut PgConnection,
    m: &MachineRow,
    batch: &str,
    pjob: &str,
    running: Value,
) -> sqlx::Result<bool> {
    let mut tx = sqlx::Connection::begin(&mut *conn).await?;
    sqlx::query("SELECT 1 FROM p_provisioner.batches WHERE batch_id = $1 FOR UPDATE")
        .bind(batch)
        .execute(&mut *tx)
        .await?;
    if batch_aborted(&mut tx, batch).await? {
        tx.rollback().await?;
        return Ok(false);
    }
    set_state(&mut tx, &m.machine_id, MachineState::Running).await?;
    step(&mut tx, pjob, "await_running", "done", None).await?;
    event(&mut tx, "machine.running", m, Some(pjob), running).await?;
    finish_job(&mut tx, pjob, "succeeded", None).await?;
    tx.commit().await?;
    Ok(true)
}

/// An aborted `all_or_nothing` batch's members, read under the batch row's lock (see
/// [`run_member`]); `None` when the batch did not abort.
pub(crate) async fn batch_members_locked(
    conn: &mut PgConnection,
    caller: &str,
    batch: &str,
) -> sqlx::Result<Option<Vec<MachineRow>>> {
    let mut tx = sqlx::Connection::begin(&mut *conn).await?;
    sqlx::query("SELECT 1 FROM p_provisioner.batches WHERE batch_id = $1 FOR UPDATE")
        .bind(batch)
        .execute(&mut *tx)
        .await?;
    if !batch_aborted(&mut tx, batch).await? {
        tx.rollback().await?;
        return Ok(None);
    }
    let members = batch_members(&mut tx, caller, batch).await?;
    tx.commit().await?;
    Ok(Some(members))
}

/// Whether an `all_or_nothing` batch lost a member (PS §7.10: the others are compensated).
pub(crate) async fn batch_aborted(conn: &mut PgConnection, batch: &str) -> sqlx::Result<bool> {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM p_provisioner.batches b JOIN p_provisioner.machines m USING (batch_id)
                         WHERE b.batch_id = $1 AND b.mode = 'all_or_nothing' AND m.state = 'failed')",
    )
    .bind(batch)
    .fetch_one(conn)
    .await
}

/// One destroy audit row (PS §7.8 D6).
#[derive(Debug, Clone)]
pub(crate) struct DestroyAudit {
    pub(crate) audit_id: String,
    pub(crate) subject: Option<String>,
    pub(crate) reason: String,
    pub(crate) mode: String,
    pub(crate) export_id: Option<String>,
    pub(crate) verified_sha256_ciphertext: Option<String>,
    pub(crate) retention_until: Option<OffsetDateTime>,
    pub(crate) approval_refs: Vec<String>,
    pub(crate) provider_confirmed_absent: bool,
}

/// Writes a destroy audit row.
pub(crate) async fn destroy_audit(
    conn: &mut PgConnection,
    m: &MachineRow,
    a: &DestroyAudit,
) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO p_provisioner.machine_destroy_audit (audit_id, caller, caller_subject, tenant_id, instance_id,
             machine_ids, target_id, reason, mode, export_id, verified_sha256_ciphertext, retention_until, approval_refs,
             provider_confirmed_absent)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14)",
    )
    .bind(&a.audit_id)
    .bind(&m.caller)
    .bind(&a.subject)
    .bind(&m.tenant_id)
    .bind(&m.instance_id)
    .bind(vec![m.machine_id.clone()])
    .bind(&m.target_id)
    .bind(&a.reason)
    .bind(&a.mode)
    .bind(&a.export_id)
    .bind(&a.verified_sha256_ciphertext)
    .bind(a.retention_until)
    .bind(&a.approval_refs)
    .bind(a.provider_confirmed_absent)
    .execute(conn)
    .await
    .map(|_| ())
}

/// Whether the static policy file owns a layer (`tenant`, `quota` or `client:<id>`).
pub(crate) async fn config_managed(
    conn: &mut PgConnection,
    caller: &str,
    tenant: &str,
    scope: &str,
) -> sqlx::Result<bool> {
    sqlx::query("SELECT 1 FROM p_provisioner.config_managed WHERE caller = $1 AND tenant_id = $2 AND scope = $3")
        .bind(caller)
        .bind(tenant)
        .bind(scope)
        .fetch_optional(conn)
        .await
        .map(|r| r.is_some())
}

/// Replaces the set of layers the static policy file owns, for this installation's callers.
pub(crate) async fn set_config_managed(
    conn: &mut PgConnection,
    callers: &[String],
    layers: &[(String, String, String)],
) -> sqlx::Result<()> {
    sqlx::query("DELETE FROM p_provisioner.config_managed WHERE caller = ANY($1)")
        .bind(callers)
        .execute(&mut *conn)
        .await?;
    for (caller, tenant, scope) in layers {
        sqlx::query("INSERT INTO p_provisioner.config_managed (caller, tenant_id, scope) VALUES ($1, $2, $3) ON CONFLICT DO NOTHING")
            .bind(caller)
            .bind(tenant)
            .bind(scope)
            .execute(&mut *conn)
            .await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::EventCursor;

    #[test]
    fn event_cursors_round_trip() {
        assert_eq!(EventCursor::parse(""), Some(EventCursor::start()));
        assert_eq!(EventCursor::parse("0"), Some(EventCursor::start()));
        let c = EventCursor::parse("4711-42").expect("a cursor");
        assert_eq!((c.xid.as_str(), c.seq), ("4711", 42));
        assert_eq!(c.to_string(), "4711-42");
        assert_eq!(EventCursor::start().to_string(), "0");
        for bad in ["x-1", "1-x", "-1", "1-", "1--2", "12"] {
            assert_eq!(EventCursor::parse(bad), None, "{bad}");
        }
    }
}
