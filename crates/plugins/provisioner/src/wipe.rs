//! Legal hold, the wipe and Ever One's own retention (spec 019 §2.5; PS §7.8 W2, W3, W5, §8.5).
//!
//! A wipe deletes every object version under the instance's prefix, crypto-shreds its keys in the
//! secrets backend, then checks — itself — that the machines, the objects, the keys and the tailnet
//! device are gone, and signs a [`WipeReport`]. Every check must pass: a wipe is never reported as a
//! partial success. `exports.retention` runs the same wipe for every instance whose newest export is
//! past `retention_until` + the grace, unless a legal hold is set, whether or not the caller's own
//! timer ever calls `:wipe`.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use base64::Engine as _;
use ever_one_platform_api::ids::request_hash;
use ever_one_platform_api::provisioner::{
    JobAccepted, LegalHoldRequest, LegalHoldView, MachineState, WipeCheck, WipeReport, WipeRequest,
};
use ever_one_platform_api::server::{Caller, IdempotencyKey, Subject, parse_body};
use ever_one_platform_api::{Code, Problem};
use ever_one_provisioner_api::labels::hostname;
use ring::signature::{ED25519, UnparsedPublicKey};
use serde_json::json;
use sqlx::{PgConnection, Row as _};
use time::OffsetDateTime;

use crate::exports::{self, prefix};
use crate::mstore::{self, MachineFilter, MachineRow};
use crate::{Outcome, Service, mint};

type Svc = Arc<Service>;

const LEASE: Duration = Duration::from_secs(300);

fn db(e: &sqlx::Error) -> Problem {
    Service::db(e)
}

/// The caller's machines of an instance, any state, newest first.
async fn instance_machines(
    conn: &mut PgConnection,
    caller: &str,
    instance: &str,
) -> sqlx::Result<Vec<MachineRow>> {
    mstore::machines(
        conn,
        caller,
        &MachineFilter {
            instance_id: Some(instance.to_owned()),
            ..MachineFilter::default()
        },
    )
    .await
}

/// The per-instance lock that serialises a legal hold, a wipe's admission and the retention sweep's
/// (spec 019: a hold set while a wipe is admitted must win or be refused, never lost).
async fn lock_instance(conn: &mut PgConnection, caller: &str, instance: &str) -> sqlx::Result<()> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 19))")
        .bind(format!("wipe\n{caller}\n{instance}"))
        .execute(conn)
        .await
        .map(|_| ())
}

fn subject_of(caller: &str, subject: Option<&str>) -> String {
    subject.map_or_else(|| caller.to_owned(), |s| format!("{caller}/{s}"))
}

// ── legal hold ─────────────────────────────────────────────────────────────────────────────

/// `PUT /v1/instances/{instance_id}/legal-hold` (decision 13).
pub(crate) async fn legal_hold(
    State(svc): State<Svc>,
    Caller(c): Caller,
    IdempotencyKey(key): IdempotencyKey,
    Subject(subject): Subject,
    Path(instance): Path<String>,
    body: Bytes,
) -> Response {
    let request: LegalHoldRequest = match parse_body(&body) {
        Ok(r) => r,
        Err(p) => return p.into_response(),
    };
    if request.reason.trim().is_empty() || request.reason.len() > 512 {
        return Problem::invalid("reason is 1–512 characters").into_response();
    }
    if request.case_ref.as_ref().is_some_and(|c| c.len() > 128) {
        return Problem::invalid("case_ref is at most 128 characters").into_response();
    }
    let hash = request_hash(
        "PUT",
        &format!("/v1/instances/{instance}/legal-hold"),
        &body,
    );
    let caller = c.caller.clone();
    let op: crate::Op =
        Box::new(move |conn| Box::pin(op_hold(conn, caller, instance, request, subject)));
    svc.idempotent(&c.caller, &key, &hash, op).await
}

async fn op_hold(
    conn: &mut PgConnection,
    caller: String,
    instance: String,
    request: LegalHoldRequest,
    subject: Option<String>,
) -> Outcome {
    let machines = instance_machines(conn, &caller, &instance)
        .await
        .map_err(|e| db(&e))?;
    let Some(newest) = machines.first() else {
        return Err(Problem::not_found(format!(
            "no instance `{instance}` with machines or exports for this caller"
        )));
    };
    lock_instance(conn, &caller, &instance)
        .await
        .map_err(|e| db(&e))?;
    if request.legal_hold
        && let Some(running) = running_wipe(conn, &caller, &instance)
            .await
            .map_err(|e| db(&e))?
    {
        return Err(Problem::new(
            Code::Conflict,
            "a wipe of this instance is already running; it cannot be held back now",
        )
        .reason("wipe_running")
        .pjob(running));
    }
    let set_by = subject_of(&caller, subject.as_deref());
    let set_at: OffsetDateTime = sqlx::query_scalar(
        "INSERT INTO p_provisioner.instance_holds (caller, instance_id, legal_hold, reason, case_ref, set_by, set_at)
         VALUES ($1, $2, $3, $4, $5, $6, now())
         ON CONFLICT (caller, instance_id) DO UPDATE
            SET legal_hold = excluded.legal_hold, reason = excluded.reason, case_ref = excluded.case_ref,
                set_by = excluded.set_by, set_at = excluded.set_at
         RETURNING set_at",
    )
    .bind(&caller)
    .bind(&instance)
    .bind(request.legal_hold)
    .bind(request.reason.trim())
    .bind(&request.case_ref)
    .bind(&set_by)
    .fetch_one(&mut *conn)
    .await
    .map_err(|e| db(&e))?;
    let entry = ever_one_audit::Entry::new(
        &ever_one_core::Principal::System,
        if request.legal_hold {
            "provisioner.legal_hold.set"
        } else {
            "provisioner.legal_hold.lifted"
        },
    )
    .target(format!("{caller}/{}", newest.tenant_id))
    .data(
        json!({ "caller": caller, "tenant_id": newest.tenant_id, "instance_id": instance,
                  "subject": subject, "reason": request.reason, "case_ref": request.case_ref }),
    );
    ever_one_audit::record(conn, &entry)
        .await
        .map_err(|error| {
            tracing::error!(%error, "provisioner: audit");
            Problem::internal()
        })?;
    let view = LegalHoldView {
        legal_hold: request.legal_hold,
        set_by,
        set_at,
    };
    serde_json::to_value(&view)
        .map(|v| (StatusCode::OK, v))
        .map_err(|_| Problem::internal())
}

// ── the wipe ───────────────────────────────────────────────────────────────────────────────

/// `POST /v1/instances/{instance_id}:wipe` (decision 14).
pub(crate) async fn instance_verb(
    State(svc): State<Svc>,
    Caller(c): Caller,
    IdempotencyKey(key): IdempotencyKey,
    Subject(subject): Subject,
    Path(segment): Path<String>,
    body: Bytes,
) -> Response {
    let Some((instance, verb)) = segment.split_once(':') else {
        return Problem::not_found(format!("no route POST /v1/instances/{segment}"))
            .into_response();
    };
    if verb != "wipe" {
        return Problem::not_found(format!("no instance verb `{verb}`")).into_response();
    }
    if svc.archive.is_none() {
        return Problem::route_not_implemented(
            "POST /v1/instances/{id}:wipe",
            "spec 019 §2.7: no archive store is configured on this installation",
        )
        .into_response();
    }
    let body_or_empty = if body.is_empty() {
        Bytes::from_static(b"{}")
    } else {
        body.clone()
    };
    let request: WipeRequest = match parse_body(&body_or_empty) {
        Ok(r) => r,
        Err(p) => return p.into_response(),
    };
    if request.approval_refs.len() > 8 || request.approval_refs.iter().any(|a| a.len() > 128) {
        return Problem::invalid("at most 8 approval_refs of at most 128 characters")
            .into_response();
    }
    let hash = request_hash("POST", &format!("/v1/instances/{segment}"), &body);
    let (caller, instance) = (c.caller.clone(), instance.to_owned());
    let op_svc = svc.clone();
    let op_instance = instance.clone();
    let op: crate::Op = Box::new(move |conn| {
        Box::pin(op_wipe(conn, op_svc, caller, op_instance, request, subject))
    });
    let response = svc.idempotent(&c.caller, &key, &hash, op).await;
    if response.status() == StatusCode::ACCEPTED {
        spawn(&svc, c.caller.clone(), instance);
    }
    response
}

#[allow(
    clippy::too_many_lines,
    reason = "each refusal of PS §2A.3 in order, then the admission"
)]
async fn op_wipe(
    conn: &mut PgConnection,
    svc: Svc,
    caller: String,
    instance: String,
    request: WipeRequest,
    subject: Option<String>,
) -> Outcome {
    let machines = instance_machines(conn, &caller, &instance)
        .await
        .map_err(|e| db(&e))?;
    let Some(newest) = machines.first() else {
        return Err(Problem::not_found(format!(
            "no instance `{instance}` with machines or exports for this caller"
        )));
    };
    // One wipe decision per instance at a time, serialised with legal holds.
    lock_instance(conn, &caller, &instance)
        .await
        .map_err(|e| db(&e))?;
    if exports::held(conn, &caller, &instance)
        .await
        .map_err(|e| db(&e))?
    {
        return Err(Problem::new(
            Code::Protected,
            "a legal hold is set on this instance: nothing is wiped",
        )
        .reason("legal_hold"));
    }
    if let Some(live) = machines.iter().find(|m| m.state != MachineState::Deleted) {
        return Err(Problem::new(
            Code::Conflict,
            format!(
                "machine `{}` of this instance is {}; destroy it first",
                live.machine_id,
                mstore::state_str(live.state)
            ),
        )
        .reason("machines_exist"));
    }
    if let Some(running) = running_wipe(conn, &caller, &instance)
        .await
        .map_err(|e| db(&e))?
    {
        return Err(
            Problem::new(Code::Conflict, "a wipe of this instance is running")
                .reason("wipe_running")
                .pjob(running),
        );
    }
    // An export still being verified or handed over writes under the prefix: wait for it.
    let busy: i64 = sqlx::query_scalar(
        "SELECT (SELECT count(*) FROM p_provisioner.exports WHERE caller = $1 AND instance_id = $2 AND state = 'verifying')
              + (SELECT count(*) FROM p_provisioner.export_handovers h JOIN p_provisioner.exports e ON e.export_id = h.export_id
                  WHERE e.caller = $1 AND e.instance_id = $2 AND h.state = 'pending')",
    )
    .bind(&caller)
    .bind(&instance)
    .fetch_one(&mut *conn)
    .await
    .map_err(|e| db(&e))?;
    if busy > 0 {
        return Err(Problem::new(
            Code::Conflict,
            "an export of this instance is being verified or handed over; retry when it is done",
        )
        .reason("exports_busy"));
    }
    let newest_until: Option<OffsetDateTime> = sqlx::query_scalar(
        "SELECT max(retention_until) FROM p_provisioner.exports
          WHERE caller = $1 AND instance_id = $2 AND state <> 'wiped'",
    )
    .bind(&caller)
    .bind(&instance)
    .fetch_one(&mut *conn)
    .await
    .map_err(|e| db(&e))?;
    // An early deletion in prod takes two people (PS §2A.3, H30).
    let early = newest_until.is_some_and(|u| OffsetDateTime::now_utc() < u);
    let distinct: BTreeSet<&str> = request
        .approval_refs
        .iter()
        .map(|a| a.trim())
        .filter(|a| !a.is_empty())
        .collect();
    if early && svc.settings.env == "prod" && distinct.len() < 2 {
        return Err(Problem::new(
            Code::Protected,
            format!(
                "a wipe before retention_until needs two distinct approval_refs in prod, it has {}",
                distinct.len()
            ),
        )
        .reason("second_approval_required"));
    }
    let wipe_id = mint("wipe");
    insert_wipe(
        conn,
        &wipe_id,
        &caller,
        &newest.tenant_id,
        &instance,
        "caller",
        subject.as_deref(),
        &request.approval_refs,
    )
    .await
    .map_err(|e| db(&e))?;
    let entry = ever_one_audit::Entry::new(&ever_one_core::Principal::System, "provisioner.wipe.requested")
        .target(format!("{caller}/{}", newest.tenant_id))
        .data(json!({ "caller": caller, "tenant_id": newest.tenant_id, "instance_id": instance, "wipe_id": wipe_id,
                      "subject": subject, "approval_refs": request.approval_refs, "early": early }));
    ever_one_audit::record(conn, &entry)
        .await
        .map_err(|error| {
            tracing::error!(%error, "provisioner: audit");
            Problem::internal()
        })?;
    let body = JobAccepted {
        pjob_id: wipe_id,
        machine_id: newest.machine_id.clone(),
        new_machine_id: None,
    };
    serde_json::to_value(&body)
        .map(|v| (StatusCode::ACCEPTED, v))
        .map_err(|_| Problem::internal())
}

async fn running_wipe(
    conn: &mut PgConnection,
    caller: &str,
    instance: &str,
) -> sqlx::Result<Option<String>> {
    sqlx::query_scalar(
        "SELECT wipe_id FROM p_provisioner.wipe_reports
          WHERE caller = $1 AND instance_id = $2 AND state = 'running' LIMIT 1",
    )
    .bind(caller)
    .bind(instance)
    .fetch_optional(conn)
    .await
}

#[allow(clippy::too_many_arguments, reason = "one row's columns")]
async fn insert_wipe(
    conn: &mut PgConnection,
    wipe_id: &str,
    caller: &str,
    tenant: &str,
    instance: &str,
    initiated_by: &str,
    subject: Option<&str>,
    approvals: &[String],
) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO p_provisioner.wipe_reports (wipe_id, caller, tenant_id, instance_id, initiated_by, subject,
             approval_refs, state)
         VALUES ($1, $2, $3, $4, $5, $6, $7, 'running')",
    )
    .bind(wipe_id)
    .bind(caller)
    .bind(tenant)
    .bind(instance)
    .bind(initiated_by)
    .bind(subject)
    .bind(approvals)
    .execute(conn)
    .await
    .map(|_| ())
}

/// Runs the running wipes of one instance (claimed by lease).
pub(crate) fn spawn(svc: &Svc, caller: String, instance: String) {
    let svc = svc.clone();
    tokio::spawn(async move {
        while let Some(claimed) = claim(&svc, Some((&caller, &instance))).await {
            run(&svc, claimed).await;
        }
    });
}

/// Takes over wipes whose process died.
pub(crate) fn recover(svc: &Svc) {
    if svc.archive.is_none() {
        return;
    }
    let svc = svc.clone();
    tokio::spawn(async move {
        while let Some(claimed) = claim(&svc, None).await {
            run(&svc, claimed).await;
        }
    });
}

struct Claimed {
    wipe_id: String,
    caller: String,
    tenant_id: String,
    instance_id: String,
    initiated_by: String,
}

async fn claim(svc: &Svc, only: Option<(&str, &str)>) -> Option<Claimed> {
    let stores = svc.archive.as_ref()?.names();
    let targets: Vec<String> = svc
        .settings
        .platform_targets
        .iter()
        .map(|t| t.target_id.clone())
        .collect();
    let mut conn = svc.pool.acquire().await.ok()?;
    // Only this installation's instances: exports in its stores, or machines on its targets.
    let r = sqlx::query(
        "UPDATE p_provisioner.wipe_reports SET lease_until = now() + make_interval(secs => $3)
          WHERE wipe_id = (
              SELECT w.wipe_id FROM p_provisioner.wipe_reports w
               WHERE w.state = 'running' AND (w.lease_until IS NULL OR w.lease_until < now())
                 AND ($1::text IS NULL OR (w.caller = $1 AND w.instance_id = $2)) AND w.caller = ANY($4)
                 AND (EXISTS (SELECT 1 FROM p_provisioner.exports e
                               WHERE e.caller = w.caller AND e.instance_id = w.instance_id AND e.store = ANY($5))
                      OR EXISTS (SELECT 1 FROM p_provisioner.machines m
                                  WHERE m.caller = w.caller AND m.instance_id = w.instance_id AND m.target_id = ANY($6)))
               ORDER BY w.created_at LIMIT 1 FOR UPDATE OF w SKIP LOCKED)
          RETURNING wipe_id, caller, tenant_id, instance_id, initiated_by",
    )
    .bind(only.map(|(c, _)| c))
    .bind(only.map(|(_, i)| i))
    .bind(i64::try_from(LEASE.as_secs()).unwrap_or(300))
    .bind(svc.settings.callers.keys().cloned().collect::<Vec<_>>())
    .bind(stores)
    .bind(targets)
    .fetch_optional(&mut *conn)
    .await
    .ok()??;
    Some(Claimed {
        wipe_id: r.try_get("wipe_id").ok()?,
        caller: r.try_get("caller").ok()?,
        tenant_id: r.try_get("tenant_id").ok()?,
        instance_id: r.try_get("instance_id").ok()?,
        initiated_by: r.try_get("initiated_by").ok()?,
    })
}

fn check(name: &str, passed: bool, evidence: impl Into<String>) -> WipeCheck {
    WipeCheck {
        check: name.to_owned(),
        passed,
        evidence: evidence.into(),
        at: OffsetDateTime::now_utc(),
    }
}

/// W2, W3 and W5 for one claimed wipe, then the signed report and its event.
#[allow(
    clippy::too_many_lines,
    reason = "the procedure of PS §8.5, step by step"
)]
async fn run(svc: &Svc, w: Claimed) {
    let beat = heartbeat(svc, &w.wipe_id);
    run_claimed(svc, &w).await;
    beat.abort();
}

/// Renews a running wipe's lease every minute.
fn heartbeat(svc: &Svc, wipe_id: &str) -> tokio::task::JoinHandle<()> {
    let (svc, id) = (svc.clone(), wipe_id.to_owned());
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_secs(60)).await;
            if let Ok(mut c) = svc.pool.acquire().await {
                let _ = sqlx::query(
                    "UPDATE p_provisioner.wipe_reports SET lease_until = now() + make_interval(secs => $2)
                      WHERE wipe_id = $1 AND state = 'running'",
                )
                .bind(&id)
                .bind(i64::try_from(LEASE.as_secs()).unwrap_or(300))
                .execute(&mut *c)
                .await;
            }
        }
    })
}

/// The preconditions read fresh: machines, exports, the hold. `Err` = the reads failed (nothing is
/// destroyed on a guess).
async fn preconditions(
    svc: &Svc,
    w: &Claimed,
) -> Result<(Vec<MachineRow>, Vec<exports::ExportRow>, bool), String> {
    let mut conn = svc.pool.acquire().await.map_err(|e| e.to_string())?;
    let machines = instance_machines(&mut conn, &w.caller, &w.instance_id)
        .await
        .map_err(|e| e.to_string())?;
    let exports = exports::instance_exports(&mut conn, &w.caller, &w.instance_id)
        .await
        .map_err(|e| e.to_string())?;
    let held = exports::held(&mut conn, &w.caller, &w.instance_id)
        .await
        .map_err(|e| e.to_string())?;
    Ok((machines, exports, held))
}

/// Whether the instance is under a legal hold right now (fails closed).
async fn held_now(svc: &Svc, w: &Claimed) -> bool {
    match svc.pool.acquire().await {
        Ok(mut conn) => exports::held(&mut conn, &w.caller, &w.instance_id)
            .await
            .unwrap_or(true),
        Err(_) => true,
    }
}

#[allow(
    clippy::too_many_lines,
    reason = "the procedure of PS §8.5, step by step"
)]
async fn run_claimed(svc: &Svc, w: &Claimed) {
    let Some(archive) = svc.archive.clone() else {
        return;
    };
    let (machines, exports, held) = match preconditions(svc, w).await {
        Ok(read) => read,
        Err(e) => {
            tracing::error!(wipe = %w.wipe_id, error = %e, "provisioner: wipe could not read its preconditions");
            let checks = vec![check(
                "preconditions",
                false,
                "the records could not be read; nothing was deleted",
            )];
            finish(svc, w, &[], &[], checks).await;
            return;
        }
    };
    let mut checks = Vec::new();
    let live = machines.iter().any(|m| m.state != MachineState::Deleted);
    if held || live {
        // A hold set (or a machine started) after the wipe was admitted stops it before anything goes.
        checks.push(check(
            "preconditions",
            false,
            if held {
                "a legal hold is set"
            } else {
                "a machine of the instance is not deleted"
            },
        ));
        finish(svc, w, &machines, &[], checks).await;
        return;
    }
    let client = exports
        .iter()
        .find_map(|e| e.client_id.clone())
        .or_else(|| machines.iter().find_map(|m| m.client_id.clone()));
    let prefix = prefix(&w.tenant_id, client.as_deref(), &w.instance_id);
    // Every configured store (an export's store, and any other one a copy could have landed in).
    let stores: BTreeSet<String> = archive.names().into_iter().collect();
    // W2: every open multipart upload, then every version and delete marker under the prefix
    // (exports, manifests, hand-overs).
    for name in &stores {
        let Some(store) = archive.store(name) else {
            continue;
        };
        match store.list_multipart(&prefix).await {
            Ok(uploads) => {
                for (key, upload) in uploads {
                    store.abort_multipart(&key, &upload).await;
                }
            }
            Err(e) => {
                tracing::warn!(wipe = %w.wipe_id, error = %e, "provisioner: wipe could not list open uploads");
            }
        }
        match store.list_versions(&prefix).await {
            Ok(versions) => {
                for v in versions {
                    if let Err(e) = store.delete_version(&v.key, &v.version_id).await {
                        tracing::warn!(wipe = %w.wipe_id, error = %e, "provisioner: wipe could not delete an object version");
                    }
                }
            }
            Err(e) => {
                tracing::warn!(wipe = %w.wipe_id, error = %e, "provisioner: wipe could not list the objects");
            }
        }
    }
    // W3: crypto-shred. Deleting the archive identity makes every copy we failed to delete unreadable.
    // A hold set meanwhile stops the shred (the objects may be gone; the keys stay for the case).
    if held_now(svc, w).await {
        checks.push(check(
            "preconditions",
            false,
            "a legal hold was set during the wipe; the keys were kept",
        ));
        finish(svc, w, &machines, &[], checks).await;
        return;
    }
    let bao = svc.identity.bao.clone();
    if let Some(bao) = &bao
        && let Err(e) = bao.shred(&w.instance_id).await
    {
        tracing::warn!(wipe = %w.wipe_id, error = %e, "provisioner: wipe could not shred the keys");
    }
    let tailnet = svc.identity.tailnet.clone();
    if let Some(t) = &tailnet
        && let Ok(Some(device)) = t.device(&hostname(&w.instance_id)).await
    {
        let _ = t.delete_device(&device.id).await;
    }
    // W5: the checks Ever One can make (PS §8.5).
    let mut found = Vec::new();
    let mut unchecked = Vec::new();
    for m in &machines {
        match svc.backend_for(&m.target_id) {
            Ok(backend) => match backend
                .find_by_labels(&crate::jobs::machine_selector(m))
                .await
            {
                Ok(resources) => found.extend(
                    resources
                        .into_iter()
                        .map(|r| format!("{} {} ({})", r.kind, r.provider_id, m.machine_id)),
                ),
                Err(e) => unchecked.push(format!("{}: {e}", m.machine_id)),
            },
            Err(e) => unchecked.push(format!("{}: {e}", m.machine_id)),
        }
    }
    checks.push(check(
        "machines_absent",
        found.is_empty() && unchecked.is_empty(),
        if found.is_empty() && unchecked.is_empty() {
            format!(
                "no server, VM or volume carries the labels of the instance's {} machine(s)",
                machines.len()
            )
        } else {
            format!("present: {found:?}; not checked: {unchecked:?}")
        },
    ));
    let (mut left, mut open) = (0usize, 0usize);
    let mut unlisted = Vec::new();
    for name in &stores {
        match archive.store(name) {
            Some(store) => {
                match store.list_versions(&prefix).await {
                    Ok(v) => left += v.len(),
                    Err(e) => unlisted.push(format!("{name}: {e}")),
                }
                match store.list_multipart(&prefix).await {
                    Ok(u) => open += u.len(),
                    Err(e) => unlisted.push(format!("{name} uploads: {e}")),
                }
            }
            None => unlisted.push(format!("{name}: not configured")),
        }
    }
    checks.push(check(
        "objects_absent",
        !stores.is_empty() && left == 0 && open == 0 && unlisted.is_empty(),
        if unlisted.is_empty() {
            format!(
                "{left} object versions and delete markers, {open} open uploads under {prefix} in {} store(s)",
                stores.len()
            )
        } else {
            format!("not listed: {unlisted:?}")
        },
    ));
    let keys = match &bao {
        Some(b) => b.remaining(&w.instance_id).await,
        None => Err("no secrets backend".to_owned()),
    };
    checks.push(match keys {
        Ok(left) if left.is_empty() => check(
            "keys_destroyed",
            true,
            "volume key, archive recipient, archive identity, role and policy absent",
        ),
        Ok(left) => check("keys_destroyed", false, format!("still present: {left:?}")),
        Err(e) => check("keys_destroyed", false, format!("not checked: {e}")),
    });
    let device = match &tailnet {
        Some(t) => t.device(&hostname(&w.instance_id)).await,
        None => Ok(None),
    };
    checks.push(match device {
        Ok(None) => check(
            "tailnet_device_absent",
            true,
            "no device under the instance's hostname",
        ),
        Ok(Some(d)) => check(
            "tailnet_device_absent",
            false,
            format!("device {} present", d.id),
        ),
        Err(e) => check("tailnet_device_absent", false, format!("not checked: {e}")),
    });
    let export_ids: Vec<String> = exports.iter().map(|e| e.export_id.clone()).collect();
    finish(svc, w, &machines, &export_ids, checks).await;
}

fn canonical(report: &WipeReport) -> String {
    let mut value = serde_json::to_value(report).unwrap_or_default();
    value["signature"] = serde_json::Value::String(String::new());
    ever_one_instance_proto::canonical_json(&value)
}

/// Whether a wipe report's signature verifies under the public key it declares (its integrity; a
/// reader pins the installation's `key_id` before trusting it).
#[must_use]
pub fn verify(report: &WipeReport) -> bool {
    let engine = base64::engine::general_purpose::STANDARD;
    let (Ok(public), Ok(signature)) = (
        engine.decode(&report.public_key),
        engine.decode(&report.signature),
    ) else {
        return false;
    };
    UnparsedPublicKey::new(&ED25519, public)
        .verify(canonical(report).as_bytes(), &signature)
        .is_ok()
}

async fn finish(
    svc: &Svc,
    w: &Claimed,
    machines: &[MachineRow],
    export_ids: &[String],
    checks: Vec<WipeCheck>,
) {
    let passed = !checks.is_empty() && checks.iter().all(|c| c.passed);
    let mut report = WipeReport {
        wipe_id: w.wipe_id.clone(),
        caller: w.caller.clone(),
        tenant_id: w.tenant_id.clone(),
        instance_id: w.instance_id.clone(),
        initiated_by: w.initiated_by.clone(),
        export_ids: export_ids.to_vec(),
        checks,
        passed,
        signed_at: OffsetDateTime::now_utc(),
        key_id: svc.statement_key.key_id.clone(),
        public_key: svc.statement_key.public_b64.clone(),
        signature: String::new(),
    };
    report.signature = svc.statement_key.sign_b64(canonical(&report).as_bytes());
    let Ok(mut conn) = svc.pool.acquire().await else {
        return;
    };
    let Ok(mut tx) = sqlx::Connection::begin(&mut *conn).await else {
        return;
    };
    let body = serde_json::to_value(&report).unwrap_or_default();
    let done = sqlx::query(
        "UPDATE p_provisioner.wipe_reports SET state = $2, report = $3, finished_at = now(), lease_until = NULL
          WHERE wipe_id = $1 AND state = 'running'",
    )
    .bind(&w.wipe_id)
    .bind(if passed { "passed" } else { "failed" })
    .bind(&body)
    .execute(&mut *tx)
    .await
    .is_ok_and(|r| r.rows_affected() == 1);
    if !done {
        return;
    }
    if passed {
        let _ = sqlx::query(
            "UPDATE p_provisioner.exports SET state = 'wiped', wiped_at = now(), lease_until = NULL
              WHERE caller = $1 AND instance_id = $2 AND state <> 'wiped'",
        )
        .bind(&w.caller)
        .bind(&w.instance_id)
        .execute(&mut *tx)
        .await;
    }
    if let Some(m) = machines.first() {
        let kind = if passed {
            "wipe.completed"
        } else {
            "wipe.failed"
        };
        let _ = mstore::event(
            &mut tx,
            kind,
            m,
            None,
            json!({ "report": body, "initiated_by": w.initiated_by }),
        )
        .await;
    }
    if tx.commit().await.is_ok() {
        if passed {
            tracing::info!(wipe = %w.wipe_id, instance = %w.instance_id, by = %w.initiated_by, "provisioner: wipe.completed");
        } else {
            tracing::error!(wipe = %w.wipe_id, instance = %w.instance_id, "provisioner: wipe.failed (needs a look)");
        }
    }
}

// ── retention ──────────────────────────────────────────────────────────────────────────────

/// Starts `exports.retention` (decision 15): every `retention_interval_s`, from one interval after
/// boot, until the service stops.
pub(crate) fn spawn_retention(svc: &Svc) {
    let Some(archive) = svc.archive.clone() else {
        return;
    };
    let pause = Duration::from_secs(archive.settings.retention_interval_s.max(1));
    let weak = Arc::downgrade(svc);
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(pause).await;
            let Some(svc) = weak.upgrade() else { break };
            sweep(&svc).await;
        }
    });
}

/// One retention pass: a wipe for every instance whose newest export is past `retention_until` +
/// the grace, with no legal hold, no live machine and no wipe running. Returns the instances.
pub(crate) async fn sweep(svc: &Svc) -> Vec<(String, String)> {
    let Some(archive) = svc.archive.clone() else {
        return Vec::new();
    };
    let Ok(mut conn) = svc.pool.acquire().await else {
        return Vec::new();
    };
    let Ok(mut tx) = sqlx::Connection::begin(&mut *conn).await else {
        return Vec::new();
    };
    // One replica at a time.
    let mine: bool = sqlx::query_scalar(
        "SELECT pg_try_advisory_xact_lock(hashtextextended('provisioner exports.retention', 19))",
    )
    .fetch_one(&mut *tx)
    .await
    .unwrap_or(false);
    if !mine {
        return Vec::new();
    }
    let callers: Vec<String> = svc.settings.callers.keys().cloned().collect();
    let due = sqlx::query(
        "SELECT e.caller, e.instance_id, min(e.tenant_id) AS tenant_id
           FROM p_provisioner.exports e
          WHERE e.caller = ANY($1) AND e.state <> 'wiped' AND e.store = ANY($3)
          GROUP BY e.caller, e.instance_id
         HAVING max(e.retention_until) + make_interval(days => $2) < now()
            AND NOT EXISTS (SELECT 1 FROM p_provisioner.instance_holds h
                             WHERE h.caller = e.caller AND h.instance_id = e.instance_id AND h.legal_hold)
            AND NOT EXISTS (SELECT 1 FROM p_provisioner.machines m
                             WHERE m.caller = e.caller AND m.instance_id = e.instance_id AND m.state <> 'deleted')
            AND NOT EXISTS (SELECT 1 FROM p_provisioner.wipe_reports w
                             WHERE w.caller = e.caller AND w.instance_id = e.instance_id AND w.state = 'running')
          LIMIT 100",
    )
    .bind(&callers)
    .bind(i32::try_from(archive.settings.retention_grace_days).unwrap_or(7))
    .bind(archive.names())
    .fetch_all(&mut *tx)
    .await
    .unwrap_or_default();
    let mut started = Vec::new();
    for r in due {
        let (Ok(caller), Ok(instance), Ok(tenant)) = (
            r.try_get::<String, _>("caller"),
            r.try_get::<String, _>("instance_id"),
            r.try_get::<String, _>("tenant_id"),
        ) else {
            continue;
        };
        if lock_instance(&mut tx, &caller, &instance).await.is_err()
            || exports::held(&mut tx, &caller, &instance)
                .await
                .unwrap_or(true)
            || running_wipe(&mut tx, &caller, &instance)
                .await
                .map_or(true, |r| r.is_some())
        {
            continue;
        }
        let wipe_id = mint("wipe");
        if insert_wipe(
            &mut tx,
            &wipe_id,
            &caller,
            &tenant,
            &instance,
            "retention",
            Some("system:retention"),
            &[],
        )
        .await
        .is_ok()
        {
            started.push((caller, instance));
        }
    }
    if tx.commit().await.is_err() {
        return Vec::new();
    }
    drop(conn);
    for (caller, instance) in &started {
        tracing::info!(%caller, %instance, "provisioner: exports.retention wipes an instance past its retention");
        spawn(svc, caller.clone(), instance.clone());
    }
    started
}
