//! Exports (spec 019 §2.2–§2.4; PS §2A.3, §7.6, §7.8 D3): a presigned multipart upload into Ever
//! One's archive bucket, **Ever One's own full verification** of what arrived, the reads, the
//! hand-over by re-encryption, and the real export gate every backend's hibernate and archive
//! destroy pass.
//!
//! Network calls to the store and the secrets backend run inside a request's idempotency
//! transaction only where the answer depends on them (opening and completing an export); the long
//! work — verification and re-encryption — runs in jobs that claim a row lease after the request
//! committed, so a replayed request never starts it twice and a dead process's work is taken over by
//! [`recover`]. No private identity, plaintext or key is ever logged or stored in Postgres, and no
//! presigned URL either: the idempotency table keeps the answers without them, and each answer
//! (first or replayed) is presigned afresh from the row.

use std::io::Read;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use ever_one_db::PgPool;
use ever_one_platform_api::ids::request_hash;
use ever_one_platform_api::provisioner::{
    ExportComplete, ExportCreated, ExportManifest, ExportRequest, ExportState, ExportView,
    HandoverRequest, HandoverSummary, HandoverView, MachineState, UploadPlan,
};
use ever_one_platform_api::server::{Caller, IdempotencyKey, Subject, json, parse_body};
use ever_one_platform_api::{Code, Problem};
use ever_one_provisioner_api::{ExportGate, ExportQuery, ExportVerdict, VerifiedExport};
use serde_json::{Value, json};
use sqlx::{PgConnection, Row as _};
use time::OffsetDateTime;

use crate::archive::{Archive, S3Store};
use crate::mstore::{self, MachineRow};
use crate::{Outcome, Service, mint};

type Svc = Arc<Service>;

/// Why an export is made (PS §2A.3).
pub(crate) const REASONS: [&str; 5] = [
    "offboarding",
    "hibernate",
    "safety",
    "incident",
    "trial_end",
];

/// Who a hand-over is for (decision 12).
pub(crate) const RECIPIENT_KINDS: [&str; 3] = ["customer", "caller_held", "restore"];

/// The part size of Ever One's own uploads (hand-over copies): S3's minimum is 5 MiB.
const COPY_PART: usize = 16 * 1024 * 1024;

/// A job's lease; renewed while it runs.
const LEASE: Duration = Duration::from_secs(300);

/// Attempts before a verification that keeps failing for an infrastructure reason gives up.
const MAX_ATTEMPTS: i32 = 5;

fn db(e: &sqlx::Error) -> Problem {
    Service::db(e)
}

fn unavailable(what: &str, error: &str) -> Problem {
    tracing::warn!(what, error, "provisioner: export dependency");
    Problem::new(
        Code::ProviderUnavailable,
        format!("{what} did not answer; retry"),
    )
}

// ── rows ───────────────────────────────────────────────────────────────────────────────────

/// One export row.
#[derive(Debug, Clone)]
pub(crate) struct ExportRow {
    pub(crate) export_id: String,
    pub(crate) caller: String,
    pub(crate) tenant_id: String,
    pub(crate) client_id: Option<String>,
    pub(crate) instance_id: String,
    pub(crate) machine_id: String,
    pub(crate) reason: String,
    pub(crate) state: String,
    pub(crate) retention_days: i32,
    pub(crate) retention_until: OffsetDateTime,
    pub(crate) store: String,
    pub(crate) object_key: String,
    pub(crate) upload_id: Option<String>,
    pub(crate) part_count: i32,
    pub(crate) manifest: Option<Value>,
    pub(crate) verification: Option<Value>,
    pub(crate) failed_check: Option<String>,
    pub(crate) failed_detail: Option<String>,
    pub(crate) created_at: OffsetDateTime,
    pub(crate) verified_at: Option<OffsetDateTime>,
}

const COLUMNS: &str = "export_id, caller, tenant_id, client_id, instance_id, machine_id, reason, state,
    retention_days, retention_until, store, object_key, upload_id, part_count, manifest, verification,
    failed_check, failed_detail, created_at, verified_at";

fn row_of(r: &sqlx::postgres::PgRow) -> sqlx::Result<ExportRow> {
    Ok(ExportRow {
        export_id: r.try_get("export_id")?,
        caller: r.try_get("caller")?,
        tenant_id: r.try_get("tenant_id")?,
        client_id: r.try_get("client_id")?,
        instance_id: r.try_get("instance_id")?,
        machine_id: r.try_get("machine_id")?,
        reason: r.try_get("reason")?,
        state: r.try_get("state")?,
        retention_days: r.try_get("retention_days")?,
        retention_until: r.try_get("retention_until")?,
        store: r.try_get("store")?,
        object_key: r.try_get("object_key")?,
        upload_id: r.try_get("upload_id")?,
        part_count: r.try_get("part_count")?,
        manifest: r.try_get("manifest")?,
        verification: r.try_get("verification")?,
        failed_check: r.try_get("failed_check")?,
        failed_detail: r.try_get("failed_detail")?,
        created_at: r.try_get("created_at")?,
        verified_at: r.try_get("verified_at")?,
    })
}

/// One of the caller's exports; `lock` takes the row lock.
pub(crate) async fn export_row(
    conn: &mut PgConnection,
    caller: &str,
    id: &str,
    lock: bool,
) -> sqlx::Result<Option<ExportRow>> {
    let sql = format!(
        "SELECT {COLUMNS} FROM p_provisioner.exports WHERE caller = $1 AND export_id = $2{}",
        if lock { " FOR UPDATE" } else { "" }
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(caller)
        .bind(id)
        .fetch_optional(conn)
        .await?;
    row.as_ref().map(row_of).transpose()
}

/// Every export of the caller's instance, newest first.
pub(crate) async fn instance_exports(
    conn: &mut PgConnection,
    caller: &str,
    instance: &str,
) -> sqlx::Result<Vec<ExportRow>> {
    let sql = format!(
        "SELECT {COLUMNS} FROM p_provisioner.exports WHERE caller = $1 AND instance_id = $2
          ORDER BY created_at DESC, export_id DESC"
    );
    sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(caller)
        .bind(instance)
        .fetch_all(conn)
        .await?
        .iter()
        .map(row_of)
        .collect()
}

/// Whether a legal hold is set on the caller's instance.
pub(crate) async fn held(
    conn: &mut PgConnection,
    caller: &str,
    instance: &str,
) -> sqlx::Result<bool> {
    let held: Option<bool> = sqlx::query_scalar(
        "SELECT legal_hold FROM p_provisioner.instance_holds WHERE caller = $1 AND instance_id = $2",
    )
    .bind(caller)
    .bind(instance)
    .fetch_optional(conn)
    .await?;
    Ok(held.unwrap_or(false))
}

async fn handovers(conn: &mut PgConnection, export: &str) -> sqlx::Result<Vec<HandoverSummary>> {
    let rows = sqlx::query(
        "SELECT handover_id, recipient_kind, recipient_fingerprint, state, created_at, expires_at
           FROM p_provisioner.export_handovers WHERE export_id = $1 ORDER BY created_at",
    )
    .bind(export)
    .fetch_all(conn)
    .await?;
    rows.iter()
        .map(|r| {
            Ok(HandoverSummary {
                handover_id: r.try_get("handover_id")?,
                recipient_kind: r.try_get("recipient_kind")?,
                recipient_fingerprint: r.try_get("recipient_fingerprint")?,
                state: r.try_get("state")?,
                created_at: r.try_get("created_at")?,
                expires_at: r.try_get("expires_at")?,
            })
        })
        .collect()
}

fn state_of(s: &str) -> ExportState {
    match s {
        "verifying" => ExportState::Verifying,
        "verified" => ExportState::Verified,
        "failed" => ExportState::Failed,
        "wiped" => ExportState::Wiped,
        _ => ExportState::Pending,
    }
}

/// Whether a wipe of the caller's instance is running (spec 019: hand-overs and verifications
/// never write objects under a prefix a wipe is clearing).
pub(crate) async fn wiping(
    conn: &mut PgConnection,
    caller: &str,
    instance: &str,
) -> sqlx::Result<bool> {
    let n: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM p_provisioner.wipe_reports WHERE caller = $1 AND instance_id = $2 AND state = 'running'",
    )
    .bind(caller)
    .bind(instance)
    .fetch_one(conn)
    .await?;
    Ok(n > 0)
}

/// The wire view of an export.
pub(crate) async fn view(
    conn: &mut PgConnection,
    svc: &Service,
    row: &ExportRow,
) -> sqlx::Result<ExportView> {
    let legal_hold = held(conn, &row.caller, &row.instance_id).await?;
    let handovers = handovers(conn, &row.export_id).await?;
    let grace = svc
        .archive
        .as_ref()
        .map_or(7, |a| a.settings.retention_grace_days);
    let v = row.verification.as_ref();
    let figure = |name: &str| v.and_then(|v| v[name].as_u64());
    let text = |name: &str| v.and_then(|v| v[name].as_str().map(str::to_owned));
    Ok(ExportView {
        export_id: row.export_id.clone(),
        instance_id: row.instance_id.clone(),
        machine_id: row.machine_id.clone(),
        reason: row.reason.clone(),
        state: state_of(&row.state),
        file_count: figure("file_count"),
        bytes: figure("bytes"),
        sha256_ciphertext: text("sha256_ciphertext"),
        sha256_tar: text("sha256_tar"),
        failed_check: row.failed_check.clone(),
        retention_until: row.retention_until,
        legal_hold,
        created_at: row.created_at,
        tenant_id: Some(row.tenant_id.clone()),
        client_id: row.client_id.clone(),
        retention_days: u16::try_from(row.retention_days).ok(),
        grace_until: Some(row.retention_until + time::Duration::days(i64::from(grace))),
        verified_at: row.verified_at,
        failed_detail: row.failed_detail.clone(),
        manifest: row
            .manifest
            .clone()
            .and_then(|m| serde_json::from_value::<ExportManifest>(m).ok()),
        handovers,
        object_key: Some(row.object_key.clone()),
    })
}

/// The prefix of an instance's objects (`<tenant>/<client or _>/<instance>/`, PS §7.6).
pub(crate) fn prefix(tenant: &str, client: Option<&str>, instance: &str) -> String {
    format!("{tenant}/{}/{instance}/", client.unwrap_or("_"))
}

fn object_key(m: &MachineRow, at: OffsetDateTime, export_id: &str) -> String {
    let stamp = at
        .format(time::macros::format_description!(
            "[year][month][day]T[hour][minute][second]Z"
        ))
        .unwrap_or_default();
    format!(
        "{}{stamp}-{export_id}.tar.zst.age",
        prefix(&m.tenant_id, m.client_id.as_deref(), &m.instance_id)
    )
}

async fn audit(
    conn: &mut PgConnection,
    action: &str,
    caller: &str,
    tenant: &str,
    subject: Option<&str>,
    data: Value,
) -> Result<(), Problem> {
    let entry = ever_one_audit::Entry::new(&ever_one_core::Principal::System, action)
        .target(format!("{caller}/{tenant}"))
        .data(json!({ "caller": caller, "tenant_id": tenant, "subject": subject, "change": data }));
    ever_one_audit::record(conn, &entry)
        .await
        .map(|_| ())
        .map_err(|error| {
            tracing::error!(%error, "provisioner: audit");
            Problem::internal()
        })
}

fn no_export(id: &str) -> Problem {
    Problem::not_found(format!("no export `{id}` for this caller"))
}

fn no_archive(route: &str) -> Problem {
    Problem::route_not_implemented(
        route,
        "spec 019 §2.7: no archive store is configured on this installation",
    )
}

// ── routes ─────────────────────────────────────────────────────────────────────────────────

/// `POST /v1/machines/{machine_id}/exports` (decision 5).
pub(crate) async fn open(
    State(svc): State<Svc>,
    Caller(c): Caller,
    IdempotencyKey(key): IdempotencyKey,
    Subject(subject): Subject,
    Path(machine): Path<String>,
    body: Bytes,
) -> Response {
    let Some(archive) = svc.archive.clone() else {
        return no_archive("POST /v1/machines/{id}/exports").into_response();
    };
    let request: ExportRequest = match parse_body(&body) {
        Ok(r) => r,
        Err(p) => return p.into_response(),
    };
    if !REASONS.contains(&request.reason.as_str()) {
        return Problem::invalid("reason is offboarding, hibernate, safety, incident or trial_end")
            .into_response();
    }
    if !(7..=180).contains(&request.retention_days) {
        return Problem::invalid("retention_days is 7–180").into_response();
    }
    if request.reason == "safety" && request.retention_days != 7 {
        return Problem::invalid("a safety export keeps 7 days (PS §7.6)").into_response();
    }
    if svc.identity.bao.is_none() {
        return Problem::route_not_implemented(
            "POST /v1/machines/{id}/exports",
            "spec 019 §2.7: no secrets backend is configured (the archive keys live there)",
        )
        .into_response();
    }
    let hash = request_hash("POST", &format!("/v1/machines/{machine}/exports"), &body);
    let caller = c.caller.clone();
    let op_svc = svc.clone();
    let op_archive = archive.clone();
    let op: crate::Op = Box::new(move |conn| {
        Box::pin(op_open(
            conn, op_svc, op_archive, caller, machine, request, subject,
        ))
    });
    let response = svc.idempotent(&c.caller, &key, &hash, op).await;
    if response.status() != StatusCode::CREATED {
        return response;
    }
    with_upload_urls(&svc, &archive, &c.caller, response).await
}

/// Reads a JSON answer back (a stored or fresh `idempotent` result).
async fn body_of<T: serde::de::DeserializeOwned>(response: Response) -> Option<T> {
    let bytes = axum::body::to_bytes(response.into_body(), 4 * 1024 * 1024)
        .await
        .ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// Adds the presigned part URLs to an `ExportCreated` answer (never stored: decision 5).
async fn with_upload_urls(
    svc: &Svc,
    archive: &Archive,
    caller: &str,
    response: Response,
) -> Response {
    let Some(mut created) = body_of::<ExportCreated>(response).await else {
        return Problem::internal().into_response();
    };
    let row = match svc.pool.acquire().await {
        Ok(mut conn) => export_row(&mut conn, caller, &created.export_id, false).await,
        Err(e) => return db(&e).into_response(),
    };
    let row = match row {
        Ok(Some(row)) => row,
        Ok(None) => return Problem::internal().into_response(),
        Err(e) => return db(&e).into_response(),
    };
    if row.state == "pending"
        && let (Some(store), Some(upload)) = (archive.store(&row.store), row.upload_id.as_deref())
    {
        let ttl = Duration::from_secs(archive.settings.upload_ttl_s);
        let parts = u32::try_from(row.part_count).unwrap_or(0);
        match (1..=parts)
            .map(|n| store.presign_part(&row.object_key, upload, n, ttl))
            .collect::<Result<Vec<_>, _>>()
        {
            Ok(urls) => {
                created.upload.urls = urls;
                created.upload.expires_at = OffsetDateTime::now_utc()
                    + time::Duration::seconds(i64::try_from(ttl.as_secs()).unwrap_or(0));
            }
            Err(e) => return unavailable("the archive store", &e.0).into_response(),
        }
    }
    json(StatusCode::CREATED, &created)
}

#[allow(
    clippy::too_many_arguments,
    reason = "the request's parts, moved into the idempotent operation"
)]
async fn op_open(
    conn: &mut PgConnection,
    svc: Svc,
    archive: Arc<Archive>,
    caller: String,
    machine: String,
    request: ExportRequest,
    subject: Option<String>,
) -> Outcome {
    let m = mstore::machine(conn, &caller, &machine)
        .await
        .map_err(|e| db(&e))?
        .ok_or_else(|| Problem::not_found(format!("no machine `{machine}` for this caller")))?;
    if m.state == MachineState::Deleted {
        return Err(
            Problem::new(Code::Conflict, "a deleted machine holds nothing to export")
                .reason("state"),
        );
    }
    let residencies = svc
        .target(&m.target_id)
        .map(|t| t.residency_codes.clone())
        .unwrap_or_default();
    let store = archive.store_for(&residencies).ok_or_else(|| {
        Problem::route_not_implemented(
            "POST /v1/machines/{id}/exports",
            "spec 019 decision 17: no archive store serves this target's residency",
        )
    })?;
    let bao = svc.identity.bao.clone().ok_or_else(Problem::internal)?;
    let recipient = bao
        .ensure_archive_key(&m.instance_id)
        .await
        .map_err(|e| unavailable("OpenBao", &e))?;
    let now = OffsetDateTime::now_utc();
    let export_id = mint("exp");
    let key = object_key(&m, now, &export_id);
    let upload_id = store
        .create_multipart(&key)
        .await
        .map_err(|e| unavailable("the archive store", &e.0))?;
    let ttl = Duration::from_secs(archive.settings.upload_ttl_s);
    let retention_until = now + time::Duration::days(i64::from(request.retention_days));
    let part_size = archive.settings.part_size();
    sqlx::query(
        "INSERT INTO p_provisioner.exports (export_id, caller, tenant_id, client_id, instance_id, machine_id, reason,
             state, retention_days, retention_until, store, object_key, upload_id, part_size, part_count, recipient)
         VALUES ($1, $2, $3, $4, $5, $6, $7, 'pending', $8, $9, $10, $11, $12, $13, $14, $15)",
    )
    .bind(&export_id)
    .bind(&caller)
    .bind(&m.tenant_id)
    .bind(&m.client_id)
    .bind(&m.instance_id)
    .bind(&m.machine_id)
    .bind(&request.reason)
    .bind(i32::from(request.retention_days))
    .bind(retention_until)
    .bind(&store.name)
    .bind(&key)
    .bind(&upload_id)
    .bind(i64::try_from(part_size).unwrap_or(i64::MAX))
    .bind(i32::try_from(archive.settings.max_parts).unwrap_or(i32::MAX))
    .bind(&recipient)
    .execute(&mut *conn)
    .await
    .map_err(|e| db(&e))?;
    audit(
        conn,
        "provisioner.export.open",
        &caller,
        &m.tenant_id,
        subject.as_deref(),
        json!({ "export_id": export_id, "instance_id": m.instance_id, "machine_id": m.machine_id,
                "reason": request.reason, "retention_days": request.retention_days }),
    )
    .await?;
    // The URLs are added to the answer outside the stored body (`with_upload_urls`).
    let body = ExportCreated {
        export_id,
        upload: UploadPlan {
            urls: Vec::new(),
            part_size,
            expires_at: now + time::Duration::seconds(i64::try_from(ttl.as_secs()).unwrap_or(0)),
        },
        retention_until,
        recipient: Some(recipient),
    };
    serde_json::to_value(&body)
        .map(|v| (StatusCode::CREATED, v))
        .map_err(|_| Problem::internal())
}

/// `POST /v1/exports/{export_id}:<verb>` (`:complete`, `:handover`).
pub(crate) async fn verb(
    State(svc): State<Svc>,
    Caller(c): Caller,
    IdempotencyKey(key): IdempotencyKey,
    Subject(subject): Subject,
    Path(segment): Path<String>,
    body: Bytes,
) -> Response {
    let Some((id, verb)) = segment.split_once(':') else {
        return Problem::not_found(format!(
            "no route POST /v1/exports/{segment}; a verb is POST /v1/exports/{{export_id}}:<verb>"
        ))
        .into_response();
    };
    let (id, verb) = (id.to_owned(), verb.to_owned());
    let Some(archive) = svc.archive.clone() else {
        return no_archive("POST /v1/exports/{id}:<verb>").into_response();
    };
    let hash = request_hash("POST", &format!("/v1/exports/{segment}"), &body);
    let caller = c.caller.clone();
    let op_svc = svc.clone();
    let op_id = id.clone();
    let op: crate::Op = match verb.as_str() {
        "complete" => {
            let request: ExportComplete = match parse_body(&body) {
                Ok(r) => r,
                Err(p) => return p.into_response(),
            };
            if let Err(p) = valid_manifest(&request.manifest) {
                return p.into_response();
            }
            let op_archive = archive.clone();
            Box::new(move |conn| {
                Box::pin(op_complete(
                    conn,
                    op_svc,
                    op_archive,
                    caller,
                    op_id,
                    request.manifest,
                ))
            })
        }
        "handover" => {
            let request: HandoverRequest = match parse_body(&body) {
                Ok(r) => r,
                Err(p) => return p.into_response(),
            };
            if !RECIPIENT_KINDS.contains(&request.recipient_kind.as_str()) {
                return Problem::invalid("recipient_kind is customer, caller_held or restore")
                    .into_response();
            }
            if !ever_one_workspace_export::valid_recipient(&request.age_recipient) {
                return Problem::invalid("age_recipient must be an age X25519 public key (age1…)")
                    .into_response();
            }
            if !(1..=72).contains(&request.ttl_h) {
                return Problem::invalid("ttl_h is 1–72").into_response();
            }
            let op_archive = archive.clone();
            Box::new(move |conn| {
                Box::pin(op_handover(
                    conn, op_archive, caller, op_id, request, subject,
                ))
            })
        }
        other => {
            return Problem::not_found(format!("no export verb `{other}`")).into_response();
        }
    };
    let response = svc.idempotent(&c.caller, &key, &hash, op).await;
    if !response.status().is_success() {
        return response;
    }
    if verb == "complete" {
        spawn(&svc, Work::Verify(id));
        return response;
    }
    spawn(&svc, Work::Handover(id));
    with_download_url(&svc, &archive, &c.caller, response).await
}

/// Adds the presigned GET of the copy to a `HandoverView` answer, valid until the hand-over's own
/// expiry (never stored).
async fn with_download_url(
    svc: &Svc,
    archive: &Archive,
    caller: &str,
    response: Response,
) -> Response {
    let Some(mut view) = body_of::<HandoverView>(response).await else {
        return Problem::internal().into_response();
    };
    let row = match svc.pool.acquire().await {
        Ok(mut conn) => sqlx::query(
            "SELECT h.object_key, h.expires_at, h.state, e.store FROM p_provisioner.export_handovers h
               JOIN p_provisioner.exports e ON e.export_id = h.export_id
              WHERE h.handover_id = $1 AND h.caller = $2",
        )
        .bind(&view.handover_id)
        .bind(caller)
        .fetch_optional(&mut *conn)
        .await
        .map_err(|e| db(&e)),
        Err(e) => Err(db(&e)),
    };
    let row = match row {
        Ok(Some(row)) => row,
        Ok(None) => return Problem::internal().into_response(),
        Err(p) => return p.into_response(),
    };
    let (Ok(key), Ok(expires_at), Ok(state), Ok(store)) = (
        row.try_get::<String, _>("object_key"),
        row.try_get::<OffsetDateTime, _>("expires_at"),
        row.try_get::<String, _>("state"),
        row.try_get::<String, _>("store"),
    ) else {
        return Problem::internal().into_response();
    };
    let left = (expires_at - OffsetDateTime::now_utc()).whole_seconds();
    view.state = Some(if left <= 0 {
        "expired".to_owned()
    } else {
        state
    });
    if left > 0
        && let Some(store) = archive.store(&store)
    {
        match store.presign_get(&key, Duration::from_secs(u64::try_from(left).unwrap_or(1))) {
            Ok(url) => view.url = url,
            Err(e) => return unavailable("the archive store", &e.0).into_response(),
        }
    }
    json(StatusCode::OK, &view)
}

fn is_hex64(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn valid_manifest(m: &ExportManifest) -> Result<(), Problem> {
    if !is_hex64(&m.sha256_tar) {
        return Err(Problem::invalid("manifest.sha256_tar is a hex SHA-256"));
    }
    if !m.sha256_ciphertext.is_empty() && !is_hex64(&m.sha256_ciphertext) {
        return Err(Problem::invalid(
            "manifest.sha256_ciphertext is a hex SHA-256",
        ));
    }
    if m.git_heads.len() > 1000
        || m.git_heads
            .iter()
            .any(|(k, v)| k.len() > 512 || v.len() > 64)
    {
        return Err(Problem::invalid("manifest.git_heads is too large"));
    }
    Ok(())
}

#[allow(
    clippy::too_many_lines,
    reason = "the completion, its replays and the store's refusal, in one transaction"
)]
async fn op_complete(
    conn: &mut PgConnection,
    svc: Svc,
    archive: Arc<Archive>,
    caller: String,
    id: String,
    manifest: ExportManifest,
) -> Outcome {
    let row = export_row(conn, &caller, &id, true)
        .await
        .map_err(|e| db(&e))?
        .ok_or_else(|| no_export(&id))?;
    match row.state.as_str() {
        "verifying" | "verified" => {
            let v = view(conn, &svc, &row).await.map_err(|e| db(&e))?;
            return serde_json::to_value(&v)
                .map(|v| (StatusCode::ACCEPTED, v))
                .map_err(|_| Problem::internal());
        }
        "failed" => {
            return Err(Problem::new(
                Code::Conflict,
                "this export failed verification; open a new one",
            )
            .reason("export_failed"));
        }
        "wiped" => {
            return Err(Problem::new(Code::Conflict, "this export was wiped").reason("wiped"));
        }
        _ => {}
    }
    let store = archive
        .store(&row.store)
        .ok_or_else(|| unavailable("the archive store", "the export's store is not configured"))?;
    let upload = row.upload_id.clone().unwrap_or_default();
    match store.list_parts(&row.object_key, &upload).await {
        Ok(parts) if parts.is_empty() => {
            return Err(Problem::new(
                Code::InvalidRequest,
                "nothing was uploaded to this export's URLs yet",
            )
            .reason("nothing_uploaded"));
        }
        Ok(parts) => {
            if let Err(e) = store
                .complete_multipart(&row.object_key, &upload, &parts)
                .await
            {
                if !e.1 {
                    return Err(unavailable("the archive store", &e.0));
                }
                // The store refused the upload itself (a part too small, a part missing): retrying
                // will not help. The export ends failed, recorded with the answer.
                sqlx::query(
                    "UPDATE p_provisioner.exports SET state = 'failed', failed_check = 'upload',
                            failed_detail = 'the store refused to complete the upload' WHERE export_id = $1",
                )
                .bind(&row.export_id)
                .execute(&mut *conn)
                .await
                .map_err(|e| db(&e))?;
                if let Some(m) = mstore::machine_any(conn, &row.machine_id)
                    .await
                    .map_err(|e| db(&e))?
                {
                    mstore::event(
                        conn,
                        "export.failed",
                        &m,
                        None,
                        json!({ "export_id": row.export_id, "check": "upload" }),
                    )
                    .await
                    .map_err(|e| db(&e))?;
                }
                let problem = Problem::new(
                    Code::InvalidRequest,
                    "the archive store refused to complete the upload (each part but the last must be the part size)",
                )
                .reason("upload_refused");
                return serde_json::to_value(&problem)
                    .map(|v| (StatusCode::UNPROCESSABLE_ENTITY, v))
                    .map_err(|_| Problem::internal());
            }
        }
        // A completion that reached the store before a database failure: the object exists.
        Err(e) => {
            if store
                .head(&row.object_key)
                .await
                .map_err(|e| unavailable("the archive store", &e.0))?
                .is_none()
            {
                return Err(unavailable("the archive store", &e.0));
            }
        }
    }
    sqlx::query(
        "UPDATE p_provisioner.exports SET state = 'verifying', manifest = $2, completed_at = now(),
                lease_until = NULL WHERE export_id = $1",
    )
    .bind(&row.export_id)
    .bind(serde_json::to_value(&manifest).unwrap_or_default())
    .execute(&mut *conn)
    .await
    .map_err(|e| db(&e))?;
    let row = export_row(conn, &caller, &id, false)
        .await
        .map_err(|e| db(&e))?
        .ok_or_else(Problem::internal)?;
    let v = view(conn, &svc, &row).await.map_err(|e| db(&e))?;
    serde_json::to_value(&v)
        .map(|v| (StatusCode::ACCEPTED, v))
        .map_err(|_| Problem::internal())
}

#[allow(
    clippy::too_many_arguments,
    reason = "the request's parts, moved into the idempotent operation"
)]
async fn op_handover(
    conn: &mut PgConnection,
    archive: Arc<Archive>,
    caller: String,
    id: String,
    request: HandoverRequest,
    subject: Option<String>,
) -> Outcome {
    let row = export_row(conn, &caller, &id, true)
        .await
        .map_err(|e| db(&e))?
        .ok_or_else(|| no_export(&id))?;
    if row.state != "verified" {
        return Err(Problem::new(
            Code::Protected,
            format!(
                "only a verified export is handed over; this one is {}",
                row.state
            ),
        )
        .reason("export_not_verified"));
    }
    if wiping(conn, &caller, &row.instance_id)
        .await
        .map_err(|e| db(&e))?
    {
        return Err(
            Problem::new(Code::Conflict, "the instance is being wiped").reason("wipe_running")
        );
    }
    if archive.store(&row.store).is_none() {
        return Err(unavailable(
            "the archive store",
            "the export's store is not configured",
        ));
    }
    let handover_id = mint("hnd");
    let copy_key = format!(
        "{}handover/{handover_id}.tar.zst.age",
        prefix(&row.tenant_id, row.client_id.as_deref(), &row.instance_id)
    );
    let expires_at = OffsetDateTime::now_utc() + time::Duration::hours(i64::from(request.ttl_h));
    let fingerprint = ever_one_workspace_export::fingerprint(&request.age_recipient);
    sqlx::query(
        "INSERT INTO p_provisioner.export_handovers (handover_id, export_id, caller, recipient_kind, recipient,
             recipient_fingerprint, object_key, state, expires_at, subject)
         VALUES ($1, $2, $3, $4, $5, $6, $7, 'pending', $8, $9)",
    )
    .bind(&handover_id)
    .bind(&row.export_id)
    .bind(&caller)
    .bind(&request.recipient_kind)
    .bind(request.age_recipient.trim())
    .bind(&fingerprint)
    .bind(&copy_key)
    .bind(expires_at)
    .bind(&subject)
    .execute(&mut *conn)
    .await
    .map_err(|e| db(&e))?;
    audit(
        conn,
        "provisioner.export.handover",
        &caller,
        &row.tenant_id,
        subject.as_deref(),
        json!({ "export_id": row.export_id, "instance_id": row.instance_id, "handover_id": handover_id,
                "recipient_kind": request.recipient_kind, "recipient_fingerprint": fingerprint,
                "expires_at": expires_at }),
    )
    .await?;
    // The URL is added outside the stored body (`with_download_url`).
    let body = HandoverView {
        handover_id,
        url: String::new(),
        expires_at,
        state: Some("pending".to_owned()),
    };
    serde_json::to_value(&body)
        .map(|v| (StatusCode::OK, v))
        .map_err(|_| Problem::internal())
}

/// `GET /v1/exports/{export_id}`.
pub(crate) async fn get(
    State(svc): State<Svc>,
    Caller(c): Caller,
    Path(id): Path<String>,
) -> Result<Response, Problem> {
    let mut conn = svc.pool.acquire().await.map_err(|e| db(&e))?;
    let row = export_row(&mut conn, &c.caller, &id, false)
        .await
        .map_err(|e| db(&e))?
        .ok_or_else(|| no_export(&id))?;
    let v = view(&mut conn, &svc, &row).await.map_err(|e| db(&e))?;
    Ok(json(StatusCode::OK, &v))
}

/// `GET /v1/instances/{instance_id}/exports`, newest first.
pub(crate) async fn list(
    State(svc): State<Svc>,
    Caller(c): Caller,
    Path(instance): Path<String>,
) -> Result<Response, Problem> {
    let mut conn = svc.pool.acquire().await.map_err(|e| db(&e))?;
    let rows = instance_exports(&mut conn, &c.caller, &instance)
        .await
        .map_err(|e| db(&e))?;
    let mut out = Vec::with_capacity(rows.len());
    for row in &rows {
        out.push(view(&mut conn, &svc, row).await.map_err(|e| db(&e))?);
    }
    Ok(json(StatusCode::OK, &out))
}

// ── jobs ───────────────────────────────────────────────────────────────────────────────────

/// Work that runs after its request committed (or that recovery took over).
#[derive(Debug, Clone)]
pub(crate) enum Work {
    /// Verify one export (decision 7).
    Verify(String),
    /// Re-encrypt the pending hand-overs of one export (decision 12).
    Handover(String),
}

/// Runs `work` on its own task.
pub(crate) fn spawn(svc: &Svc, work: Work) {
    let svc = svc.clone();
    tokio::spawn(async move {
        match work {
            Work::Verify(id) => verify_job(&svc, &id).await,
            Work::Handover(id) => {
                while let Some(h) = claim_handover(&svc, Some(&id)).await {
                    handover_job(&svc, h).await;
                }
            }
        }
    });
}

/// Takes over the work a dead process left: verifications and hand-overs whose lease expired.
pub(crate) async fn recover(svc: &Svc) {
    let Some(archive) = svc.archive.clone() else {
        return;
    };
    let Ok(mut conn) = svc.pool.acquire().await else {
        return;
    };
    let callers: Vec<String> = svc.settings.callers.keys().cloned().collect();
    // Verifications that kept failing for an infrastructure reason (or kept killing their process)
    // end failed instead of being taken over forever.
    let exhausted = sqlx::query(
        "UPDATE p_provisioner.exports SET state = 'failed', failed_check = 'unavailable',
                failed_detail = 'verification did not finish after the allowed attempts', lease_until = NULL
          WHERE state = 'verifying' AND (lease_until IS NULL OR lease_until < now()) AND attempts >= $3
            AND caller = ANY($1) AND store = ANY($2)
          RETURNING export_id, machine_id",
    )
    .bind(&callers)
    .bind(archive.names())
    .bind(MAX_ATTEMPTS)
    .fetch_all(&mut *conn)
    .await
    .unwrap_or_default();
    for r in exhausted {
        let (Ok(id), Ok(machine)) = (
            r.try_get::<String, _>("export_id"),
            r.try_get::<String, _>("machine_id"),
        ) else {
            continue;
        };
        if let Ok(Some(m)) = mstore::machine_any(&mut conn, &machine).await {
            let _ = mstore::event(
                &mut conn,
                "export.failed",
                &m,
                None,
                json!({ "export_id": id, "check": "unavailable" }),
            )
            .await;
        }
    }
    let ids: Vec<String> = sqlx::query_scalar(
        "SELECT export_id FROM p_provisioner.exports
          WHERE state = 'verifying' AND (lease_until IS NULL OR lease_until < now()) AND caller = ANY($1)
            AND store = ANY($2) AND attempts < $3
          ORDER BY completed_at LIMIT 20",
    )
    .bind(&callers)
    .bind(archive.names())
    .bind(MAX_ATTEMPTS)
    .fetch_all(&mut *conn)
    .await
    .unwrap_or_default();
    drop(conn);
    for id in ids {
        spawn(svc, Work::Verify(id));
    }
    let svc = svc.clone();
    tokio::spawn(async move {
        while let Some(h) = claim_handover(&svc, None).await {
            handover_job(&svc, h).await;
        }
    });
}

/// Renews `sql` (one row's lease) every minute until dropped.
fn heartbeat(svc: &Svc, sql: &'static str, id: String) -> tokio::task::JoinHandle<()> {
    let svc = svc.clone();
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_secs(60)).await;
            if let Ok(mut c) = svc.pool.acquire().await {
                let _ = sqlx::query(sqlx::AssertSqlSafe(sql))
                    .bind(&id)
                    .bind(i64::try_from(LEASE.as_secs()).unwrap_or(300))
                    .execute(&mut *c)
                    .await;
            }
        }
    })
}

/// The object's bytes as a blocking reader (the verifier and the re-encryption run on blocking
/// threads): chunks arrive through a bounded channel from an async download.
struct Download {
    rx: tokio::sync::mpsc::Receiver<Result<Bytes, String>>,
    chunk: Bytes,
    failed: Arc<AtomicBool>,
    /// Set when the caller gave up (the verification's time limit): the next read fails, so the
    /// blocking reader ends instead of running on.
    cancelled: Arc<AtomicBool>,
}

impl Read for Download {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        loop {
            if self.cancelled.load(Ordering::Relaxed) {
                return Err(std::io::Error::other("cancelled"));
            }
            if !self.chunk.is_empty() {
                let n = out.len().min(self.chunk.len());
                out[..n].copy_from_slice(&self.chunk[..n]);
                self.chunk = self.chunk.slice(n..);
                return Ok(n);
            }
            match self.rx.blocking_recv() {
                Some(Ok(chunk)) => self.chunk = chunk,
                Some(Err(e)) => {
                    self.failed.store(true, Ordering::Relaxed);
                    return Err(std::io::Error::other(format!("the download failed: {e}")));
                }
                None => return Ok(0),
            }
        }
    }
}

/// Streams `key` from `store` into a [`Download`]; `failed` is raised when the transfer (not the
/// content) failed.
async fn download(
    store: &S3Store,
    key: &str,
) -> Result<
    (
        Download,
        Arc<AtomicBool>,
        Arc<AtomicBool>,
        tokio::task::JoinHandle<()>,
    ),
    String,
> {
    let mut response = store.get(key).await.map_err(|e| e.0)?;
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<Bytes, String>>(16);
    let pump = tokio::spawn(async move {
        loop {
            match response.chunk().await {
                Ok(Some(chunk)) => {
                    if tx.send(Ok(chunk)).await.is_err() {
                        break;
                    }
                }
                Ok(None) => break,
                Err(e) => {
                    let _ = tx.send(Err(e.without_url().to_string())).await;
                    break;
                }
            }
        }
    });
    let failed = Arc::new(AtomicBool::new(false));
    let cancelled = Arc::new(AtomicBool::new(false));
    Ok((
        Download {
            rx,
            chunk: Bytes::new(),
            failed: failed.clone(),
            cancelled: cancelled.clone(),
        },
        failed,
        cancelled,
        pump,
    ))
}

/// How one verification ended.
enum Verdict {
    Verified(ever_one_workspace_export::Figures),
    Failed(String, String),
    /// Infrastructure, not the export: try again later.
    Retry(String),
}

async fn verify_job(svc: &Svc, id: &str) {
    let Some(archive) = svc.archive.clone() else {
        return;
    };
    // Claim the row: only one verifier at a time, and never a verified one again.
    let claimed = match svc.pool.acquire().await {
        Ok(mut c) => {
            let sql = format!(
                "UPDATE p_provisioner.exports SET lease_until = now() + make_interval(secs => $2), attempts = attempts + 1
                  WHERE export_id = $1 AND state = 'verifying' AND (lease_until IS NULL OR lease_until < now())
                    AND attempts < $3
                  RETURNING {COLUMNS}, attempts"
            );
            sqlx::query(sqlx::AssertSqlSafe(sql))
                .bind(id)
                .bind(i64::try_from(LEASE.as_secs()).unwrap_or(300))
                .bind(MAX_ATTEMPTS)
                .fetch_optional(&mut *c)
                .await
                .ok()
                .flatten()
                .and_then(|r| Some((row_of(&r).ok()?, r.try_get::<i32, _>("attempts").ok()?)))
        }
        Err(_) => None,
    };
    let Some((row, attempts)) = claimed else {
        return;
    };
    let beat = heartbeat(
        svc,
        "UPDATE p_provisioner.exports SET lease_until = now() + make_interval(secs => $2)
          WHERE export_id = $1 AND state = 'verifying'",
        row.export_id.clone(),
    );
    let verdict = verify_one(svc, &archive, &row).await;
    beat.abort();
    let verdict = match verdict {
        Verdict::Retry(why) if attempts >= MAX_ATTEMPTS => Verdict::Failed(
            "unavailable".to_owned(),
            format!("verification could not run after {attempts} attempts: {why}"),
        ),
        v => v,
    };
    conclude_verification(svc, &archive, &row, verdict).await;
}

async fn verify_one(svc: &Svc, archive: &Archive, row: &ExportRow) -> Verdict {
    let Some(store) = archive.store(&row.store) else {
        return Verdict::Retry(format!("store `{}` is not configured", row.store));
    };
    let Some(bao) = svc.identity.bao.clone() else {
        return Verdict::Retry("no secrets backend".to_owned());
    };
    let identity = match bao.archive_identity(&row.instance_id).await {
        Ok(Some(i)) => i,
        Ok(None) => {
            return Verdict::Failed(
                "decrypt".to_owned(),
                "the instance's archive identity is gone".to_owned(),
            );
        }
        Err(e) => return Verdict::Retry(e),
    };
    let size = match store.head(&row.object_key).await {
        Ok(Some(n)) => n,
        Ok(None) => {
            return Verdict::Failed(
                "object_missing".to_owned(),
                "the export's object is not in the archive bucket".to_owned(),
            );
        }
        Err(e) => return Verdict::Retry(e.0),
    };
    let manifest: ever_one_workspace_export::Manifest = match row
        .manifest
        .clone()
        .and_then(|m| serde_json::from_value::<ExportManifest>(m).ok())
    {
        Some(m) => ever_one_workspace_export::Manifest {
            file_count: m.file_count,
            bytes: m.bytes,
            sha256_tar: m.sha256_tar,
            sha256_ciphertext: m.sha256_ciphertext,
            git_heads: m.git_heads,
            skipped: m.skipped,
            format: m.format,
        },
        None => return Verdict::Failed("manifest".to_owned(), "no manifest".to_owned()),
    };
    let (reader, failed, cancelled, pump) = match download(&store, &row.object_key).await {
        Ok(d) => d,
        Err(e) => return Verdict::Retry(e),
    };
    let limit = archive.settings.verify_limit(size);
    let task = tokio::task::spawn_blocking(move || {
        ever_one_workspace_export::verify(reader, &identity, &manifest)
    });
    let outcome = tokio::time::timeout(limit, task).await;
    cancelled.store(true, Ordering::Relaxed);
    pump.abort();
    match outcome {
        Err(_) => Verdict::Failed(
            "timeout".to_owned(),
            format!("verification did not finish within {}s", limit.as_secs()),
        ),
        Ok(Err(_)) => Verdict::Retry("the verifier stopped".to_owned()),
        Ok(Ok(Err(e))) if failed.load(Ordering::Relaxed) && !cancelled.load(Ordering::Relaxed) => {
            Verdict::Retry(e.detail)
        }
        Ok(Ok(Err(e))) => Verdict::Failed(e.check.as_str().to_owned(), e.detail),
        Ok(Ok(Ok(figures))) if figures.ciphertext_bytes != size => Verdict::Failed(
            "size".to_owned(),
            format!(
                "{} bytes read, the store says {size}",
                figures.ciphertext_bytes
            ),
        ),
        Ok(Ok(Ok(figures))) => Verdict::Verified(figures),
    }
}

async fn conclude_verification(svc: &Svc, archive: &Archive, row: &ExportRow, verdict: Verdict) {
    let Ok(mut conn) = svc.pool.acquire().await else {
        return;
    };
    let machine = mstore::machine_any(&mut conn, &row.machine_id)
        .await
        .ok()
        .flatten();
    match verdict {
        Verdict::Retry(why) => {
            tracing::warn!(export = %row.export_id, why, "provisioner: export verification will be retried");
            // Back off: the next recovery after the lease takes it again.
            let _ = sqlx::query(
                "UPDATE p_provisioner.exports SET lease_until = now() + interval '1 minute' WHERE export_id = $1",
            )
            .bind(&row.export_id)
            .execute(&mut *conn)
            .await;
        }
        Verdict::Failed(check, detail) => {
            tracing::warn!(export = %row.export_id, check, "provisioner: export.failed");
            let done = sqlx::query(
                "UPDATE p_provisioner.exports SET state = 'failed', failed_check = $2, failed_detail = $3,
                        lease_until = NULL WHERE export_id = $1 AND state = 'verifying'",
            )
            .bind(&row.export_id)
            .bind(&check)
            .bind(&detail)
            .execute(&mut *conn)
            .await
            .is_ok_and(|r| r.rows_affected() == 1);
            if done && let Some(m) = &machine {
                let _ = mstore::event(
                    &mut conn,
                    "export.failed",
                    m,
                    None,
                    json!({ "export_id": row.export_id, "check": check }),
                )
                .await;
            }
        }
        Verdict::Verified(f) => {
            let verification = json!({
                "file_count": f.file_count, "bytes": f.bytes, "sha256_ciphertext": f.sha256_ciphertext,
                "sha256_tar": f.sha256_tar, "ciphertext_bytes": f.ciphertext_bytes,
                "checked_at": OffsetDateTime::now_utc(),
            });
            let done = sqlx::query(
                "UPDATE p_provisioner.exports SET state = 'verified', verification = $2, verified_at = now(),
                        lease_until = NULL WHERE export_id = $1 AND state = 'verifying'",
            )
            .bind(&row.export_id)
            .bind(&verification)
            .execute(&mut *conn)
            .await
            .is_ok_and(|r| r.rows_affected() == 1);
            if !done {
                return;
            }
            tracing::info!(export = %row.export_id, files = f.file_count, bytes = f.bytes, "provisioner: export.verified");
            if let Some(m) = &machine {
                let _ = mstore::event(
                    &mut conn,
                    "export.verified",
                    m,
                    None,
                    json!({ "export_id": row.export_id, "file_count": f.file_count, "bytes": f.bytes,
                            "sha256_ciphertext": f.sha256_ciphertext, "sha256_tar": f.sha256_tar,
                            "retention_until": row.retention_until }),
                )
                .await;
            }
            let clearing = wiping(&mut conn, &row.caller, &row.instance_id)
                .await
                .unwrap_or(true);
            drop(conn);
            // `manifest.json` next to the object (PS §7.6): the producer's manifest and Ever One's
            // own figures. Best effort; the row is the record. Never while a wipe clears the prefix.
            if !clearing && let Some(store) = archive.store(&row.store) {
                let doc = json!({ "export_id": row.export_id, "manifest": row.manifest, "verification": verification });
                if let Err(e) = store
                    .put(
                        &format!("{}.manifest.json", row.object_key),
                        Bytes::from(doc.to_string()),
                    )
                    .await
                {
                    tracing::warn!(export = %row.export_id, error = %e, "provisioner: writing manifest.json");
                }
            }
        }
    }
}

/// A claimed hand-over and its export.
struct Claimed {
    handover_id: String,
    recipient: String,
    recipient_kind: String,
    object_key: String,
    expires_at: OffsetDateTime,
    export: ExportRow,
}

async fn claim_handover(svc: &Svc, export: Option<&str>) -> Option<Claimed> {
    let stores = svc.archive.as_ref()?.names();
    let mut conn = svc.pool.acquire().await.ok()?;
    let r = sqlx::query(
        "UPDATE p_provisioner.export_handovers SET lease_until = now() + make_interval(secs => $2)
          WHERE handover_id = (
              SELECT h.handover_id FROM p_provisioner.export_handovers h
                JOIN p_provisioner.exports e ON e.export_id = h.export_id
               WHERE h.state = 'pending' AND (h.lease_until IS NULL OR h.lease_until < now())
                 AND ($1::text IS NULL OR h.export_id = $1) AND h.caller = ANY($3) AND e.store = ANY($4)
               ORDER BY h.created_at LIMIT 1 FOR UPDATE OF h SKIP LOCKED)
          RETURNING handover_id, export_id, caller, recipient, recipient_kind, object_key, expires_at",
    )
    .bind(export)
    .bind(i64::try_from(LEASE.as_secs()).unwrap_or(300))
    .bind(svc.settings.callers.keys().cloned().collect::<Vec<_>>())
    .bind(stores)
    .fetch_optional(&mut *conn)
    .await
    .ok()??;
    let caller: String = r.try_get("caller").ok()?;
    let export_id: String = r.try_get("export_id").ok()?;
    let export = export_row(&mut conn, &caller, &export_id, false)
        .await
        .ok()??;
    Some(Claimed {
        handover_id: r.try_get("handover_id").ok()?,
        recipient: r.try_get("recipient").ok()?,
        recipient_kind: r.try_get("recipient_kind").ok()?,
        object_key: r.try_get("object_key").ok()?,
        expires_at: r.try_get("expires_at").ok()?,
        export,
    })
}

/// A blocking writer that hands full parts to an async uploader.
struct Parts {
    tx: tokio::sync::mpsc::Sender<Bytes>,
    buf: Vec<u8>,
}

impl std::io::Write for Parts {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        self.buf.extend_from_slice(data);
        if self.buf.len() >= COPY_PART {
            let part = std::mem::replace(&mut self.buf, Vec::with_capacity(COPY_PART));
            self.tx
                .blocking_send(Bytes::from(part))
                .map_err(|_| std::io::Error::other("the uploader stopped"))?;
        }
        Ok(data.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Parts {
    fn finish(mut self) -> std::io::Result<()> {
        if !self.buf.is_empty() {
            let part = std::mem::take(&mut self.buf);
            self.tx
                .blocking_send(Bytes::from(part))
                .map_err(|_| std::io::Error::other("the uploader stopped"))?;
        }
        Ok(())
    }
}

async fn handover_job(svc: &Svc, h: Claimed) {
    let beat = heartbeat(
        svc,
        "UPDATE p_provisioner.export_handovers SET lease_until = now() + make_interval(secs => $2)
          WHERE handover_id = $1 AND state = 'pending'",
        h.handover_id.clone(),
    );
    let outcome = reencrypt_copy(svc, &h).await;
    beat.abort();
    let Ok(mut conn) = svc.pool.acquire().await else {
        return;
    };
    let machine = mstore::machine_any(&mut conn, &h.export.machine_id)
        .await
        .ok()
        .flatten();
    let (state, kind, data) = match &outcome {
        Ok(()) => (
            "ready",
            "export.handover_ready",
            json!({ "export_id": h.export.export_id, "handover_id": h.handover_id,
                    "recipient_kind": h.recipient_kind, "expires_at": h.expires_at }),
        ),
        Err(e) => {
            tracing::warn!(handover = %h.handover_id, error = %e, "provisioner: hand-over failed");
            (
                "failed",
                "export.handover_failed",
                json!({ "export_id": h.export.export_id, "handover_id": h.handover_id,
                        "recipient_kind": h.recipient_kind }),
            )
        }
    };
    let done = sqlx::query(
        "UPDATE p_provisioner.export_handovers SET state = $2, failed_detail = $3, lease_until = NULL,
                ready_at = CASE WHEN $2 = 'ready' THEN now() ELSE ready_at END
          WHERE handover_id = $1 AND state = 'pending'",
    )
    .bind(&h.handover_id)
    .bind(state)
    .bind(outcome.err())
    .execute(&mut *conn)
    .await
    .is_ok_and(|r| r.rows_affected() == 1);
    if done && let Some(m) = &machine {
        let _ = mstore::event(&mut conn, kind, m, None, data).await;
    }
}

/// The re-encrypted copy (decision 12): the verified object, decrypted with the instance identity
/// and encrypted to the recipient, uploaded in parts. Neither the plaintext nor the identity leaves
/// memory.
async fn reencrypt_copy(svc: &Svc, h: &Claimed) -> Result<(), String> {
    let archive = svc.archive.clone().ok_or("no archive")?;
    let store = archive
        .store(&h.export.store)
        .ok_or_else(|| format!("store `{}` is not configured", h.export.store))?;
    let bao = svc.identity.bao.clone().ok_or("no secrets backend")?;
    let identity = bao
        .archive_identity(&h.export.instance_id)
        .await?
        .ok_or("the instance's archive identity is gone")?;
    if h.export.state != "verified" {
        return Err(format!("the export is {}", h.export.state));
    }
    let (reader, _, cancelled, pump) = download(&store, &h.export.object_key).await?;
    let upload_id = store
        .create_multipart(&h.object_key)
        .await
        .map_err(|e| e.0)?;
    let (tx, mut rx) = tokio::sync::mpsc::channel::<Bytes>(2);
    let recipient = h.recipient.clone();
    let sealer = tokio::task::spawn_blocking(move || {
        let parts = Parts {
            tx,
            buf: Vec::with_capacity(COPY_PART),
        };
        let (parts, _, _) =
            ever_one_workspace_export::reencrypt(reader, &identity, &recipient, parts)
                .map_err(|e| e.to_string())?;
        parts.finish().map_err(|e| e.to_string())
    });
    let mut etags = Vec::new();
    let mut upload_error = None;
    while let Some(part) = rx.recv().await {
        let n = u32::try_from(etags.len() + 1).unwrap_or(u32::MAX);
        match store.upload_part(&h.object_key, &upload_id, n, part).await {
            Ok(etag) => etags.push((n, etag)),
            Err(e) => {
                upload_error = Some(e.0);
                break;
            }
        }
    }
    drop(rx);
    if upload_error.is_some() {
        cancelled.store(true, Ordering::Relaxed);
    }
    let joined = sealer
        .await
        .map_err(|_| "the re-encryption stopped".to_owned());
    pump.abort();
    let failure = upload_error.or_else(|| match &joined {
        Ok(Ok(())) => None,
        Ok(Err(e)) | Err(e) => Some(e.clone()),
    });
    if let Some(e) = failure {
        store.abort_multipart(&h.object_key, &upload_id).await;
        return Err(e);
    }
    // The export may have been wiped (or a wipe started) while the copy was made: then nothing is
    // completed under its prefix.
    let still = match svc.pool.acquire().await {
        Ok(mut conn) => {
            let verified = export_row(&mut conn, &h.export.caller, &h.export.export_id, false)
                .await
                .ok()
                .flatten()
                .is_some_and(|e| e.state == "verified");
            verified
                && !wiping(&mut conn, &h.export.caller, &h.export.instance_id)
                    .await
                    .unwrap_or(true)
        }
        Err(_) => false,
    };
    if !still {
        store.abort_multipart(&h.object_key, &upload_id).await;
        return Err("the export was wiped or is being wiped".to_owned());
    }
    store
        .complete_multipart(&h.object_key, &upload_id, &etags)
        .await
        .map_err(|e| e.0)
}

// ── the gate ───────────────────────────────────────────────────────────────────────────────

/// The real export gate (decision 9): a verified, unwiped export of the instance, the caller's,
/// opened at or after the start of the machine's last running period.
pub(crate) struct ArchiveGate {
    pub(crate) pool: PgPool,
}

impl std::fmt::Debug for ArchiveGate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ArchiveGate").finish_non_exhaustive()
    }
}

#[async_trait]
impl ExportGate for ArchiveGate {
    async fn verified_export(&self, q: &ExportQuery) -> ExportVerdict {
        let Ok(mut conn) = self.pool.acquire().await else {
            return ExportVerdict::Refused(
                "the export gate cannot read its records; nothing is destroyed".to_owned(),
            );
        };
        let found = if let Some(id) = &q.export_id {
            export_row(&mut conn, &q.caller, id, false).await
        } else {
            let sql = format!(
                "SELECT {COLUMNS} FROM p_provisioner.exports
                  WHERE caller = $1 AND instance_id = $2 AND state = 'verified'
                    AND ($3::timestamptz IS NULL OR created_at >= $3)
                  ORDER BY created_at DESC LIMIT 1"
            );
            sqlx::query(sqlx::AssertSqlSafe(sql))
                .bind(&q.caller)
                .bind(&q.instance_id)
                .bind(q.running_since)
                .fetch_optional(&mut *conn)
                .await
                .and_then(|r| r.as_ref().map(row_of).transpose())
        };
        let row = match found {
            Ok(Some(row)) => row,
            Ok(None) => {
                return ExportVerdict::Refused(match &q.export_id {
                    Some(id) => format!("export `{id}` does not exist for this caller"),
                    None => "no verified export of the instance since its last running period (export before destroy)".to_owned(),
                });
            }
            Err(error) => {
                tracing::error!(%error, "provisioner: export gate");
                return ExportVerdict::Refused(
                    "the export gate cannot read its records; nothing is destroyed".to_owned(),
                );
            }
        };
        if row.instance_id != q.instance_id {
            return ExportVerdict::Refused(format!(
                "export `{}` belongs to another instance",
                row.export_id
            ));
        }
        if row.state != "verified" {
            return ExportVerdict::Refused(format!(
                "export `{}` is {}, not verified",
                row.export_id, row.state
            ));
        }
        if q.running_since.is_some_and(|since| row.created_at < since) {
            return ExportVerdict::Refused(format!(
                "export `{}` was opened before the machine's last running period began: export again",
                row.export_id
            ));
        }
        let Some(sha) = row
            .verification
            .as_ref()
            .and_then(|v| v["sha256_ciphertext"].as_str().map(str::to_owned))
        else {
            return ExportVerdict::Refused(format!(
                "export `{}` has no verification record",
                row.export_id
            ));
        };
        ExportVerdict::Verified(VerifiedExport {
            export_id: row.export_id,
            verified_at: row.verified_at.unwrap_or(row.created_at),
            retention_until: row.retention_until,
            verified_sha256_ciphertext: sha,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::{is_hex64, prefix, valid_manifest};
    use ever_one_platform_api::provisioner::ExportManifest;

    #[test]
    fn manifests_and_keys_are_checked() {
        assert!(is_hex64(&"a".repeat(64)));
        assert!(!is_hex64("abc"));
        let mut m = ExportManifest {
            file_count: 1,
            bytes: 2,
            sha256_tar: "0".repeat(64),
            ..ExportManifest::default()
        };
        assert!(valid_manifest(&m).is_ok());
        m.sha256_ciphertext = "zz".into();
        assert!(valid_manifest(&m).is_err());
        assert_eq!(prefix("t", None, "i"), "t/_/i/");
        assert_eq!(prefix("t", Some("c"), "i"), "t/c/i/");
    }
}
