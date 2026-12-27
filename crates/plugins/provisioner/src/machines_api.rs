//! Machines v0 (spec 015 decisions 18–22): the machine routes of the Provisioner API.
//!
//! A write is admitted inside the idempotency transaction — quota, policy, placement, the rows, the
//! job, the first event and the `202` answer — and its backend work is handed to the driver
//! ([`crate::jobs`]) only once that transaction committed (the request's nonce keys the hand-off).
//! A replayed key never starts work twice. Verbs whose epic has not landed answer
//! `501 not_implemented` naming it; nothing is faked.

use std::sync::Arc;
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::rejection::QueryRejection;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use ever_one_platform_api::ids::request_hash;
use ever_one_platform_api::policy::Placement;
use ever_one_platform_api::provisioner::{
    BatchAccepted, BatchMember, BatchRequest, BatchView, Channel, DestroyRequest, EventPage,
    HibernateRequest, Isolation, JobAccepted, JobStep, JobView, MachineAccepted, MachinePage,
    MachineSpec, MachineState, Mode, ResumeRequest, SizeClass, StopRequest,
};
use ever_one_platform_api::server::{Caller, IdempotencyKey, Subject, json, parse_body};
use ever_one_platform_api::{Code, Problem};
use ever_one_provisioner_api::{
    DestroyReason, DestroyTarget, ExportQuery, ExportVerdict, MachineRef, Operation, rules,
};
use serde::Deserialize;
use serde_json::json;
use sqlx::PgConnection;

use crate::api::{admit, required_labels};
use crate::jobs::{self, Work};
use crate::mstore::{self, JobRow, MachineFilter, MachineRow};
use crate::{Outcome, Service, mint, store};

type Svc = Arc<Service>;

fn db(e: &sqlx::Error) -> Problem {
    Service::db(e)
}

async fn acquire(svc: &Service) -> Result<sqlx::pool::PoolConnection<sqlx::Postgres>, Problem> {
    svc.pool.acquire().await.map_err(|e| db(&e))
}

/// The id part of a path segment (`mch_…:verb` → `mch_…`).
fn id_of(segment: &str) -> &str {
    segment.split_once(':').map_or(segment, |(id, _)| id)
}

fn no_machine(id: &str) -> Problem {
    Problem::not_found(format!("no machine `{}` for this caller", id_of(id)))
}

const fn size_str(size: SizeClass) -> &'static str {
    match size {
        SizeClass::Small => "small",
        SizeClass::Standard => "standard",
        SizeClass::Heavy => "heavy",
        SizeClass::Xheavy => "xheavy",
    }
}

const fn channel_str(channel: Channel) -> &'static str {
    match channel {
        Channel::Stable => "stable",
        Channel::Canary => "canary",
    }
}

/// The `creating` row a placed member becomes. Every VM backend answers both isolations with a VM.
fn new_row(
    caller: &str,
    spec: &MachineSpec,
    placement: &Placement,
    group: Option<&str>,
    batch: Option<&str>,
) -> Result<MachineRow, Problem> {
    let target_id = placement.chosen.clone().ok_or_else(Problem::internal)?;
    let candidate = placement
        .candidates
        .iter()
        .find(|c| c.target_id == target_id);
    let backend = candidate.map(|c| c.backend.clone()).unwrap_or_default();
    let size = spec.size_class();
    Ok(MachineRow {
        machine_id: mint("mch"),
        caller: caller.to_owned(),
        tenant_id: spec.tenant_id.clone(),
        client_id: spec.client_id.clone(),
        instance_id: spec.instance_id.clone(),
        labels: spec.labels.clone(),
        managed: spec.managed,
        mode: spec.mode,
        isolation: if backend == "k8s" {
            placement.isolation
        } else {
            Isolation::Vm
        },
        target_id,
        backend,
        size_class: size_str(size).to_owned(),
        vcpu: size.shape().0,
        disk_gb: spec.machine.disk_gb.unwrap_or(80),
        image_channel: channel_str(spec.image.channel).to_owned(),
        image_version: spec.image.version.clone(),
        provider_server_id: None,
        location: None,
        size_name: None,
        ipv4: None,
        state: MachineState::Creating,
        group_id: group.map(str::to_owned),
        batch_id: batch.map(str::to_owned),
        identity_issued: false,
        est_cost_eur_hour: candidate.and_then(|c| c.est_cost_eur_hour),
        created_at: time::OffsetDateTime::now_utc(),
        last_running_at: None,
        running_since: None,
        reached_running_at: None,
        tailnet_device_id: None,
        tailnet_ip: None,
        tailnet_tags: Vec::new(),
        identity_serial: None,
        identity_expires_at: None,
        identity_idem_key: None,
        ready_at: None,
        volume_provider_id: None,
        predecessor_machine_id: None,
    })
}

/// `501` when the chosen target's backend cannot create yet (Kubernetes, say).
fn creatable(svc: &Service, row: &MachineRow) -> Result<(), Problem> {
    if svc.backends.implements(&row.backend, Operation::Create) {
        Ok(())
    } else {
        Err(Problem::not_implemented(
            "create",
            &row.backend,
            &row.target_id,
        ))
    }
}

/// A new running job of `kind` on `m`.
async fn new_job(conn: &mut PgConnection, m: &MachineRow, kind: &str) -> Result<String, Problem> {
    let pjob = mint("pjob");
    mstore::insert_job(
        conn,
        &JobRow {
            pjob_id: pjob.clone(),
            caller: m.caller.clone(),
            tenant_id: m.tenant_id.clone(),
            kind: kind.to_owned(),
            machine_id: Some(m.machine_id.clone()),
            state: "running".to_owned(),
            steps: json!([]),
            last_error: None,
        },
    )
    .await
    .map_err(|e| db(&e))?;
    Ok(pjob)
}

/// P1's rows for one member (PS §7.3): the machine, its `machine.provision` job and
/// `machine.creating`; the spec (with the write-only token) waits in memory for the commit.
async fn enqueue(
    conn: &mut PgConnection,
    svc: &Service,
    row: MachineRow,
    spec: MachineSpec,
    nonce: &str,
) -> Result<MachineAccepted, Problem> {
    mstore::insert_machine(conn, &row)
        .await
        .map_err(|e| db(&e))?;
    let pjob = new_job(conn, &row, "machine.provision").await?;
    mstore::event(
        conn,
        "machine.creating",
        &row,
        Some(&pjob),
        json!({ "target_id": row.target_id, "backend": row.backend }),
    )
    .await
    .map_err(|e| db(&e))?;
    svc.hand_off(
        nonce,
        Work::Provision {
            pjob: pjob.clone(),
            machine_id: row.machine_id.clone(),
            spec: Box::new(spec),
        },
    );
    Ok(MachineAccepted {
        machine_id: row.machine_id,
        pjob_id: pjob,
        state: MachineState::Creating,
    })
}

fn accepted<T: serde::Serialize>(body: &T) -> Outcome {
    serde_json::to_value(body)
        .map(|v| (StatusCode::ACCEPTED, v))
        .map_err(|_| Problem::internal())
}

/// Runs an idempotent write and hands its work to the driver once it committed with `202`. It runs
/// on its own task: a client that disconnects mid-request cannot drop the future between the commit
/// and the hand-off (which would strand the job, or keep a token in the hand-off map).
async fn run(
    svc: &Svc,
    caller: &str,
    key: &str,
    hash: &str,
    nonce: &str,
    op: crate::Op,
) -> Response {
    let (svc, caller, key, hash, nonce) = (
        svc.clone(),
        caller.to_owned(),
        key.to_owned(),
        hash.to_owned(),
        nonce.to_owned(),
    );
    let task = tokio::spawn(async move {
        let response = svc.idempotent(&caller, &key, &hash, op).await;
        svc.release(&nonce, response.status() == StatusCode::ACCEPTED);
        response
    });
    task.await
        .unwrap_or_else(|_| Problem::internal().into_response())
}

/// One machine per instance (`409 conflict {reason: instance_has_machine}`), and an instance id is
/// one caller's for good (`instance_taken`, spec 018 decision 25): its hostname, OpenBao role and
/// SPIFFE id derive from it. Runs under the admission lock.
async fn instance_free(
    conn: &mut PgConnection,
    caller: &str,
    instance: &str,
) -> Result<(), Problem> {
    match mstore::instance_busy(conn, caller, instance)
        .await
        .map_err(|e| db(&e))?
    {
        Some((_, owner)) if owner != caller => Err(Problem::new(
            Code::Conflict,
            format!("instance `{instance}` belongs to another caller"),
        )
        .reason("instance_taken")),
        Some((machine, _)) => Err(Problem::new(
            Code::Conflict,
            format!("instance `{instance}` already has machine `{machine}`; destroy it first (this build has no upgrade flow)"),
        )
        .reason("instance_has_machine")),
        None => Ok(()),
    }
}

// ── create ─────────────────────────────────────────────────────────────────────────────────

/// `POST /v1/machines`.
pub(crate) async fn create_machine(
    State(svc): State<Svc>,
    Caller(c): Caller,
    IdempotencyKey(key): IdempotencyKey,
    body: Bytes,
) -> Response {
    // Body validation comes before the idempotency key (spec 014 decision 9).
    let spec = match parse_body::<MachineSpec>(&body).and_then(|spec| {
        spec.validate(&required_labels(&svc, &c.caller))
            .map_err(Problem::invalid)?;
        Ok(spec)
    }) {
        Ok(spec) => spec,
        Err(problem) => return problem.into_response(),
    };
    let hash = request_hash("POST", "/v1/machines", &body);
    let nonce = mint("req");
    let (op_svc, caller, op_nonce) = (svc.clone(), c.caller.clone(), nonce.clone());
    let op: crate::Op = Box::new(move |conn| {
        Box::pin(async move {
            let placed = admit(conn, &op_svc, &caller, std::slice::from_ref(&spec), true).await?;
            instance_free(conn, &caller, &spec.instance_id).await?;
            let placement = placed.first().ok_or_else(Problem::internal)?;
            let row = new_row(&caller, &spec, placement, None, None)?;
            creatable(&op_svc, &row)?;
            accepted(&enqueue(conn, &op_svc, row, spec, &op_nonce).await?)
        })
    });
    run(&svc, &c.caller, &key, &hash, &nonce, op).await
}

/// `POST /v1/batches` (PS §7.10): admitted as a whole, before any backend call.
pub(crate) async fn create_batch(
    State(svc): State<Svc>,
    Caller(c): Caller,
    IdempotencyKey(key): IdempotencyKey,
    body: Bytes,
) -> Response {
    let batch = match parse_body::<BatchRequest>(&body).and_then(|batch| {
        batch
            .validate(&required_labels(&svc, &c.caller))
            .map_err(Problem::invalid)?;
        let mut seen = std::collections::BTreeSet::new();
        if !batch
            .items
            .iter()
            .all(|i| seen.insert(i.instance_id.as_str()))
        {
            return Err(Problem::invalid("a batch names each instance once"));
        }
        Ok(batch)
    }) {
        Ok(batch) => batch,
        Err(problem) => return problem.into_response(),
    };
    let hash = request_hash("POST", "/v1/batches", &body);
    let nonce = mint("req");
    let (op_svc, caller, op_nonce) = (svc.clone(), c.caller.clone(), nonce.clone());
    let op: crate::Op = Box::new(move |conn| {
        Box::pin(async move {
            let placed = admit(conn, &op_svc, &caller, &batch.items, batch.same_target).await?;
            for item in &batch.items {
                instance_free(conn, &caller, &item.instance_id).await?;
            }
            let batch_id = mint("bat");
            let rows = batch
                .items
                .iter()
                .zip(&placed)
                .map(|(spec, p)| new_row(&caller, spec, p, Some(&batch.group_id), Some(&batch_id)))
                .collect::<Result<Vec<_>, _>>()?;
            for row in &rows {
                creatable(&op_svc, row)?;
            }
            mstore::insert_batch(conn, &caller, &batch_id, &batch.group_id, &batch.mode)
                .await
                .map_err(|e| db(&e))?;
            let mut machines = Vec::with_capacity(rows.len());
            for (row, spec) in rows.into_iter().zip(batch.items) {
                machines.push(enqueue(conn, &op_svc, row, spec, &op_nonce).await?);
            }
            accepted(&BatchAccepted { batch_id, machines })
        })
    });
    run(&svc, &c.caller, &key, &hash, &nonce, op).await
}

// ── reads ──────────────────────────────────────────────────────────────────────────────────

/// `GET /v1/machines/{machine_id}`.
pub(crate) async fn get_machine(
    State(svc): State<Svc>,
    Caller(c): Caller,
    Path(machine): Path<String>,
) -> Result<Response, Problem> {
    let mut conn = acquire(&svc).await?;
    let row = mstore::machine(&mut conn, &c.caller, id_of(&machine))
        .await
        .map_err(|e| db(&e))?
        .ok_or_else(|| no_machine(&machine))?;
    Ok(json(StatusCode::OK, &row.view()))
}

/// `GET /v1/machines?instance_id=&tenant_id=&client_id=&group_id=&label=k:v&state=&target_id=`.
pub(crate) async fn list_machines(
    State(svc): State<Svc>,
    Caller(c): Caller,
    query: Result<Query<MachineFilter>, QueryRejection>,
) -> Result<Response, Problem> {
    let Query(filter) = query.map_err(|e| Problem::invalid(e.body_text()))?;
    if filter.label.as_deref().is_some_and(|l| !l.contains(':')) {
        return Err(Problem::invalid("label is <key>:<value>"));
    }
    let mut conn = acquire(&svc).await?;
    let rows = mstore::machines(&mut conn, &c.caller, &filter)
        .await
        .map_err(|e| db(&e))?;
    Ok(json(
        StatusCode::OK,
        &MachinePage {
            items: rows.iter().map(MachineRow::view).collect(),
            next_cursor: None,
        },
    ))
}

fn job_view(j: &JobRow) -> JobView {
    let steps = j
        .steps
        .as_array()
        .map(|steps| {
            steps
                .iter()
                .map(|s| JobStep {
                    step: s["step"].as_str().unwrap_or_default().to_owned(),
                    state: match s["state"].as_str() {
                        Some("done") => "succeeded",
                        Some(other) => other,
                        None => "pending",
                    }
                    .to_owned(),
                    attempts: s["attempts"]
                        .as_u64()
                        .and_then(|n| u32::try_from(n).ok())
                        .unwrap_or(1),
                    last_error: s["last_error"].as_str().map(str::to_owned),
                })
                .collect()
        })
        .unwrap_or_default();
    JobView {
        pjob_id: j.pjob_id.clone(),
        kind: j.kind.clone(),
        state: j.state.clone(),
        machine_id: j.machine_id.clone(),
        steps,
    }
}

/// `GET /v1/jobs/{pjob_id}`.
pub(crate) async fn get_job(
    State(svc): State<Svc>,
    Caller(c): Caller,
    Path(job): Path<String>,
) -> Result<Response, Problem> {
    let mut conn = acquire(&svc).await?;
    let row = mstore::job(&mut conn, &c.caller, &job)
        .await
        .map_err(|e| db(&e))?
        .ok_or_else(|| Problem::not_found(format!("no job `{job}` for this caller")))?;
    Ok(json(StatusCode::OK, &job_view(&row)))
}

/// `GET /v1/batches/{batch_id}`: `provisioning` while a member is being created, `ready` when
/// every member runs, `failed` when every member failed, else `partial`.
pub(crate) async fn get_batch(
    State(svc): State<Svc>,
    Caller(c): Caller,
    Path(batch): Path<String>,
) -> Result<Response, Problem> {
    let mut conn = acquire(&svc).await?;
    let (group_id, _mode) = mstore::batch(&mut conn, &c.caller, &batch)
        .await
        .map_err(|e| db(&e))?
        .ok_or_else(|| Problem::not_found(format!("no batch `{batch}` for this caller")))?;
    let rows = mstore::batch_members(&mut conn, &c.caller, &batch)
        .await
        .map_err(|e| db(&e))?;
    let mut members = Vec::with_capacity(rows.len());
    for m in &rows {
        let job = mstore::provision_job(&mut conn, &m.machine_id)
            .await
            .map_err(|e| db(&e))?;
        let step = job.as_ref().and_then(|j| {
            j.steps
                .as_array()
                .and_then(|s| s.last())
                .and_then(|s| s["step"].as_str())
                .map(str::to_owned)
        });
        members.push(BatchMember {
            instance_id: m.instance_id.clone(),
            machine_id: m.machine_id.clone(),
            state: m.state,
            step,
            error: job.and_then(|j| j.last_error),
        });
    }
    let all = |state: MachineState| members.iter().all(|m| m.state == state);
    let state = if members.iter().any(|m| m.state == MachineState::Creating) {
        "provisioning"
    } else if all(MachineState::Running) {
        "ready"
    } else if all(MachineState::Failed) {
        "failed"
    } else {
        "partial"
    };
    Ok(json(
        StatusCode::OK,
        &BatchView {
            batch_id: batch,
            group_id,
            state: state.to_owned(),
            members,
        },
    ))
}

/// `GET /v1/events` query.
#[derive(Debug, Deserialize)]
pub(crate) struct EventsQuery {
    after: Option<String>,
    wait: Option<u64>,
}

/// `GET /v1/events?after=&wait=`: the caller's events after the cursor, oldest first; with `wait`
/// (≤ 30 s) an empty page is a long poll.
pub(crate) async fn events(
    State(svc): State<Svc>,
    Caller(c): Caller,
    query: Result<Query<EventsQuery>, QueryRejection>,
) -> Result<Response, Problem> {
    let Query(q) = query.map_err(|e| Problem::invalid(e.body_text()))?;
    let after = mstore::EventCursor::parse(q.after.as_deref().unwrap_or_default())
        .ok_or_else(|| Problem::invalid("after is the cursor of an earlier page"))?;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(q.wait.unwrap_or(0).min(30));
    loop {
        let (events, cursor) = {
            let mut conn = acquire(&svc).await?;
            mstore::events(&mut conn, &c.caller, &after)
                .await
                .map_err(|e| db(&e))?
        };
        if !events.is_empty() || tokio::time::Instant::now() >= deadline {
            return Ok(json(
                StatusCode::OK,
                &EventPage {
                    events,
                    cursor: cursor.to_string(),
                },
            ));
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

// ── verbs ──────────────────────────────────────────────────────────────────────────────────

/// A lifecycle verb the provisioner runs.
enum Verb {
    Start,
    Stop(StopRequest),
    Hibernate(HibernateRequest),
    Resume(ResumeRequest),
    Destroy(DestroyRequest, DestroyReason),
}

/// The epic a verb waits on (spec 015 decision 20; spec 018 §2.6), or `None` for a verb the API
/// does not have.
fn not_built_why(verb: &str) -> Option<&'static str> {
    Some(match verb {
        "rejoin" => {
            "spec 018 §2.6: re-enrollment delivery (Proxmox only through the guest agent, Hetzner needs Tailscale SSH)"
        }
        "upgrade-image" | "cutover" | "resize" | "snapshot" | "quarantine" => {
            "spec 018 §2.6: upgrade, resize, snapshot and quarantine follow provisioner v1"
        }
        _ => return None,
    })
}

fn parse_verb(verb: &str, body: &Bytes) -> Result<Verb, Problem> {
    let body: &[u8] = if body.is_empty() { b"{}" } else { body };
    let body = Bytes::copy_from_slice(body);
    Ok(match verb {
        "start" => Verb::Start,
        "stop" => {
            let r: StopRequest = parse_body(&body)?;
            if !matches!(r.mode.as_str(), "graceful" | "force") {
                return Err(Problem::invalid("mode is graceful or force"));
            }
            if !(1..=3600).contains(&r.timeout_s) {
                return Err(Problem::invalid("timeout_s is 1–3600"));
            }
            Verb::Stop(r)
        }
        "hibernate" => Verb::Hibernate(parse_body(&body)?),
        "resume" => Verb::Resume(parse_body(&body)?),
        "destroy" => {
            let r: DestroyRequest = parse_body(&body)?;
            if !matches!(r.mode.as_str(), "archive" | "destroy_now") {
                return Err(Problem::invalid("mode is archive or destroy_now"));
            }
            let reason = jobs::reason_of(&r.reason).ok_or_else(|| {
                Problem::invalid("reason is one of provision_failed, eval_runner, upgrade_old_machine, hibernate, offboarding, wipe, trial, incident")
            })?;
            if r.mode == "destroy_now"
                && !matches!(
                    reason,
                    DestroyReason::ProvisionFailed | DestroyReason::EvalRunner
                )
            {
                return Err(Problem::invalid(
                    "destroy_now is only for reason provision_failed or eval_runner (a machine that never held a client workspace); anything else is an archive destroy",
                ));
            }
            if r.approval_refs.len() > 8 || r.approval_refs.iter().any(|a| a.len() > 128) {
                return Err(Problem::invalid(
                    "at most 8 approval_refs of at most 128 characters",
                ));
            }
            Verb::Destroy(r, reason)
        }
        other => {
            return Err(not_built_why(other).map_or_else(
                || Problem::not_found(format!("no verb `{other}` on machines")),
                |why| {
                    Problem::route_not_implemented(
                        &format!("POST /v1/machines/{{id}}:{other}"),
                        why,
                    )
                },
            ));
        }
    })
}

/// `POST /v1/machines/{machine_id}:<verb>`.
pub(crate) async fn machine_verb(
    State(svc): State<Svc>,
    Caller(c): Caller,
    IdempotencyKey(key): IdempotencyKey,
    Subject(subject): Subject,
    Path(segment): Path<String>,
    body: Bytes,
) -> Response {
    let Some((id, verb)) = segment.split_once(':') else {
        return Problem::not_found(format!(
            "no route POST /v1/machines/{segment}; a lifecycle verb is POST /v1/machines/{{machine_id}}:<verb>"
        ))
        .into_response();
    };
    let (id, verb_name) = (id.to_owned(), verb.to_owned());
    // An unknown machine is `404` whatever the verb (PS §2A.3).
    match acquire(&svc).await {
        Ok(mut conn) => match mstore::machine(&mut conn, &c.caller, &id).await {
            Ok(Some(_)) => {}
            Ok(None) => return no_machine(&id).into_response(),
            Err(e) => return db(&e).into_response(),
        },
        Err(problem) => return problem.into_response(),
    }
    match verb_name.as_str() {
        "issue-identity" => return crate::identity::issue(&svc, &c.caller, &id, &key, &body).await,
        "renew-identity" => return crate::identity::renew(&svc, &c.caller, &id, &body).await,
        "rotate-identity" => return crate::identity::rotate(&svc, &c.caller, &id, &body).await,
        "revoke" => return crate::identity::revoke(&svc, &c.caller, &id, &body).await,
        _ => {}
    }
    let verb = match parse_verb(&verb_name, &body) {
        Ok(verb) => verb,
        Err(problem) => return problem.into_response(),
    };
    // Spec 019: the export gate reads its own records, so it is asked before the idempotency
    // transaction (a plugin's pool may hold a single connection); `op_verb` then checks that the
    // machine did not start another running period in between.
    let gated = match &verb {
        Verb::Hibernate(r) => gate_before(&svc, &c.caller, &id, r.export_id.clone(), true).await,
        Verb::Destroy(r, _) if r.mode == "archive" => {
            gate_before(&svc, &c.caller, &id, r.export_id.clone(), false).await
        }
        _ => Ok(None),
    };
    let gated = match gated {
        Ok(g) => g,
        Err(problem) => return problem.into_response(),
    };
    let hash = request_hash("POST", &format!("/v1/machines/{segment}"), &body);
    let nonce = mint("req");
    let (op_svc, caller, op_nonce) = (svc.clone(), c.caller.clone(), nonce.clone());
    let op: crate::Op = Box::new(move |conn| {
        Box::pin(op_verb(
            conn, op_svc, caller, id, verb, subject, op_nonce, gated,
        ))
    });
    run(&svc, &c.caller, &key, &hash, &nonce, op).await
}

/// The gate's verdict for a machine, asked outside any transaction (spec 019).
struct Gated {
    running_since: Option<time::OffsetDateTime>,
    verdict: Result<ever_one_provisioner_api::VerifiedExport, Problem>,
}

/// Asks the export gate for `machine` before the request's transaction; `hibernate` asks only for
/// the backends whose hibernation destroys the server (Hetzner; spec 018 decisions 8, 20).
async fn gate_before(
    svc: &Svc,
    caller: &str,
    machine: &str,
    export_id: Option<String>,
    hibernate: bool,
) -> Result<Option<Gated>, Problem> {
    let m = {
        let mut conn = acquire(svc).await?;
        mstore::machine(&mut conn, caller, machine)
            .await
            .map_err(|e| db(&e))?
            .ok_or_else(|| no_machine(machine))?
    };
    if hibernate && m.backend != "hetzner" {
        return Ok(None);
    }
    Ok(Some(Gated {
        running_since: m.running_since,
        verdict: verified(svc, &m, export_id).await,
    }))
}

/// The gate's verdict taken before the transaction, if the machine is still in the running period
/// it was asked for.
fn gated_verdict(
    gated: Option<Gated>,
    m: &MachineRow,
) -> Result<ever_one_provisioner_api::VerifiedExport, Problem> {
    let Some(g) = gated else {
        return Err(Problem::new(
            Code::Conflict,
            "the machine changed while the request was admitted; retry",
        )
        .reason("changed"));
    };
    if g.running_since != m.running_since {
        return Err(Problem::new(
            Code::Conflict,
            "the machine started another running period while the request was admitted; retry",
        )
        .reason("changed"));
    }
    g.verdict
}

#[allow(
    clippy::too_many_lines,
    clippy::too_many_arguments,
    reason = "one arm per verb, each with its PS rules"
)]
async fn op_verb(
    conn: &mut PgConnection,
    svc: Svc,
    caller: String,
    id: String,
    verb: Verb,
    subject: Option<String>,
    nonce: String,
    gated: Option<Gated>,
) -> Outcome {
    let found = mstore::machine(conn, &caller, &id)
        .await
        .map_err(|e| db(&e))?
        .ok_or_else(|| no_machine(&id))?;
    // Serialises lifecycle writes of the tenant: one job per machine (PS §7.2).
    store::lock_tenant(conn, &caller, &found.tenant_id)
        .await
        .map_err(|e| db(&e))?;
    let m = mstore::machine(conn, &caller, &id)
        .await
        .map_err(|e| db(&e))?
        .ok_or_else(|| no_machine(&id))?;
    if let Some(pjob) = mstore::running_job(conn, &m.machine_id)
        .await
        .map_err(|e| db(&e))?
    {
        return Err(Problem::new(
            Code::Conflict,
            format!("job `{pjob}` is running on this machine; one lifecycle job at a time"),
        )
        .reason("job_running")
        .pjob(pjob));
    }
    let wrong_state = |verb: &str| {
        Problem::new(
            Code::Conflict,
            format!(
                "`:{verb}` does not apply to a machine in state `{}`",
                mstore::state_str(m.state)
            ),
        )
        .reason("state")
    };
    let work = match verb {
        Verb::Start => {
            if m.state != MachineState::Stopped {
                return Err(wrong_state("start"));
            }
            let quota = store::quota(conn, &caller, &m.tenant_id)
                .await
                .map_err(|e| db(&e))?
                .ok_or_else(Problem::internal)?;
            let used = mstore::usage(conn, &caller, &m.tenant_id)
                .await
                .map_err(|e| db(&e))?;
            if used.running.saturating_add(1) > quota.max_running
                || used.vcpu.saturating_add(m.vcpu) > quota.max_vcpu
            {
                return Err(Problem::quota(
                    "tenant",
                    "the tenant's running machines or vCPU are at their quota",
                ));
            }
            let pjob = new_job(conn, &m, "machine.start").await?;
            Work::Power {
                pjob,
                machine_id: m.machine_id.clone(),
                start: true,
                force: false,
                timeout: Duration::from_secs(90),
            }
        }
        Verb::Stop(r) => {
            if m.state != MachineState::Running {
                return Err(wrong_state("stop"));
            }
            let pjob = new_job(conn, &m, "machine.stop").await?;
            Work::Power {
                pjob,
                machine_id: m.machine_id.clone(),
                start: false,
                force: r.mode == "force",
                timeout: Duration::from_secs(u64::from(r.timeout_s)),
            }
        }
        Verb::Hibernate(_) => {
            if !matches!(m.state, MachineState::Running | MachineState::Stopped) {
                return Err(wrong_state("hibernate"));
            }
            if m.backend == "k8s" {
                return Err(Problem::route_not_implemented(
                    "POST /v1/machines/{id}:hibernate on Kubernetes",
                    "the Kubernetes backend does not hibernate yet",
                ));
            }
            // Export before destroy: the gate first, before anything moves.
            // On Proxmox hibernation is a stop (nothing is destroyed; spec 018 decision 8).
            let export = if m.backend == "hetzner" {
                Some(gated_verdict(gated, &m)?)
            } else {
                None
            };
            let pjob = new_job(conn, &m, "machine.hibernate").await?;
            Work::Hibernate {
                pjob,
                machine_id: m.machine_id.clone(),
                export,
                subject,
            }
        }
        Verb::Resume(r) => {
            let recreate = m.state == MachineState::Hibernated && m.backend == "hetzner";
            if !matches!(m.state, MachineState::Stopped | MachineState::Hibernated) {
                return Err(wrong_state("resume"));
            }
            let quota = store::quota(conn, &caller, &m.tenant_id)
                .await
                .map_err(|e| db(&e))?
                .ok_or_else(Problem::internal)?;
            let used = mstore::usage(conn, &caller, &m.tenant_id)
                .await
                .map_err(|e| db(&e))?;
            if used.running.saturating_add(1) > quota.max_running
                || used.vcpu.saturating_add(m.vcpu) > quota.max_vcpu
            {
                return Err(Problem::quota(
                    "tenant",
                    "the tenant's running machines or vCPU are at their quota",
                ));
            }
            if !recreate {
                let pjob = new_job(conn, &m, "machine.start").await?;
                let work = Work::Power {
                    pjob: pjob.clone(),
                    machine_id: m.machine_id.clone(),
                    start: true,
                    force: false,
                    timeout: Duration::from_secs(90),
                };
                svc.hand_off(&nonce, work);
                return accepted(&JobAccepted {
                    pjob_id: pjob,
                    machine_id: m.machine_id,
                    new_machine_id: None,
                });
            }
            // A hibernated Hetzner machine: a new machine on the same target with the kept volume
            // (spec 018 decision 9).
            let Some(enrollment) = r.enrollment else {
                return Err(Problem::invalid(
                    "a hibernated machine resumes as a new machine: enrollment {token, expires_at} is required",
                ));
            };
            if m.volume_provider_id.is_none() {
                return Err(Problem::new(
                    Code::Conflict,
                    "the hibernated machine kept no volume to resume from",
                )
                .reason("no_volume"));
            }
            let target = svc.target(&m.target_id).ok_or_else(Problem::internal)?;
            let spec: MachineSpec = serde_json::from_value(json!({
                "instance_id": m.instance_id, "tenant_id": m.tenant_id, "client_id": m.client_id,
                "labels": m.labels, "managed": m.managed, "mode": m.mode,
                "residency": target.residency_codes.first().cloned().unwrap_or_default(),
                "backend": m.backend, "target_id": m.target_id,
                "machine": { "disk_gb": m.disk_gb },
                "image": { "channel": m.image_channel, "version": m.image_version },
                "enrollment": enrollment,
            }))
            .map_err(|_| Problem::internal())?;
            mstore::set_state(conn, &m.machine_id, MachineState::Deleted)
                .await
                .map_err(|e| db(&e))?;
            let mut row = m.clone();
            row.machine_id = mint("mch");
            row.state = MachineState::Creating;
            row.provider_server_id = None;
            row.ipv4 = None;
            row.identity_issued = false;
            row.ready_at = None;
            row.created_at = time::OffsetDateTime::now_utc();
            row.last_running_at = None;
            row.running_since = None;
            row.reached_running_at = None;
            row.predecessor_machine_id = Some(m.machine_id.clone());
            row.batch_id = None;
            let created = enqueue(conn, &svc, row, spec, &nonce).await?;
            return accepted(&JobAccepted {
                pjob_id: created.pjob_id,
                machine_id: m.machine_id,
                new_machine_id: Some(created.machine_id),
            });
        }
        Verb::Destroy(r, reason) => {
            if m.state == MachineState::Deleted {
                return Err(wrong_state("destroy"));
            }
            let request = ever_one_provisioner_api::DestroyRequest {
                target: DestroyTarget::Machine(MachineRef {
                    provider: jobs::kind_of(&m.backend),
                    provider_id: m.provider_server_id.clone().unwrap_or_default(),
                    machine_id: m.machine_id.clone(),
                }),
                reason,
                approval_ids: r.approval_refs.clone(),
                export_ref: r.export_id.clone(),
            };
            let export = if r.mode == "destroy_now" {
                // Only what never held a workspace (spec 015 decision 20): a failed provisioning
                // that never ran, or an eval runner. A machine that ran may have enrolled with its
                // caller and hold a client workspace, whatever Ever One knows of its identity.
                // A resumed machine carries its predecessor's volume: never "never ran".
                let never_ran = m.state == MachineState::Failed
                    && m.reached_running_at.is_none()
                    && !m.identity_issued
                    && m.predecessor_machine_id.is_none();
                match reason {
                    DestroyReason::ProvisionFailed if !never_ran => {
                        return Err(Problem::new(
                            Code::Protected,
                            "this machine ran, so it may hold a client workspace: destroy_now with provision_failed is only for a failed machine that never ran; archive it (export before destroy)",
                        )
                        .reason("export_not_verified"));
                    }
                    DestroyReason::EvalRunner if m.mode != Mode::Eval => {
                        return Err(Problem::invalid("eval_runner is only for eval machines"));
                    }
                    _ => {}
                }
                rules::destroy_preconditions(&request, &svc.settings.env)
                    .map_err(|e| e.problem(&m.backend, &m.target_id))?;
                None
            } else {
                // PS §3.2: the approval rule, then the export gate (decision 22).
                let mut needs = request.clone();
                needs.export_ref =
                    Some(r.export_id.clone().unwrap_or_else(|| "pending".to_owned()));
                rules::destroy_preconditions(&needs, &svc.settings.env)
                    .map_err(|e| e.problem(&m.backend, &m.target_id))?;
                Some(gated_verdict(gated, &m)?)
            };
            let pjob = new_job(conn, &m, "machine.destroy").await?;
            Work::Destroy {
                pjob,
                machine_id: m.machine_id.clone(),
                reason,
                mode: r.mode.clone(),
                approvals: r.approval_refs.clone(),
                export,
                subject,
            }
        }
    };
    let pjob = work.pjob().to_owned();
    svc.hand_off(&nonce, work);
    accepted(&JobAccepted {
        pjob_id: pjob,
        machine_id: m.machine_id,
        new_machine_id: None,
    })
}

/// The export gate's verdict for `m` (spec 015 decision 22): `423 protected {export_not_verified}`
/// unless the registered gate verified the export.
async fn verified(
    svc: &Service,
    m: &MachineRow,
    export_id: Option<String>,
) -> Result<ever_one_provisioner_api::VerifiedExport, Problem> {
    let query = ExportQuery {
        caller: m.caller.clone(),
        tenant_id: m.tenant_id.clone(),
        instance_id: m.instance_id.clone(),
        machine_id: m.machine_id.clone(),
        export_id,
        // Spec 019 decision 9: an export opened in the machine's last running period (the caller
        // drained the runtime before it exported, PS §2A.5).
        running_since: m.running_since,
    };
    match svc.gates.get().verified_export(&query).await {
        ExportVerdict::Verified(export) => Ok(export),
        ExportVerdict::Refused(detail) => {
            Err(Problem::new(Code::Protected, detail).reason("export_not_verified"))
        }
    }
}

// ── routes not implemented yet ─────────────────────────────────────────────────────────────

/// `PUT /v1/machines/{id}/egress`, not implemented: no signed egress set reaches the machine's
/// agent yet.
pub(crate) async fn machine_egress(
    State(svc): State<Svc>,
    Caller(c): Caller,
    Path(machine): Path<String>,
) -> Result<Response, Problem> {
    known(&svc, &c.caller, &machine).await?;
    Err(Problem::route_not_implemented(
        "PUT /v1/machines/{id}/egress",
        "egress updates travel to the instance agent",
    ))
}

async fn known(svc: &Service, caller: &str, machine: &str) -> Result<(), Problem> {
    let mut conn = acquire(svc).await?;
    mstore::machine(&mut conn, caller, id_of(machine))
        .await
        .map_err(|e| db(&e))?
        .map(|_| ())
        .ok_or_else(|| no_machine(machine))
}
