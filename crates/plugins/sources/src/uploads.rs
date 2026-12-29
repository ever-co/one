//! Uploads (spec 029 / H08 decision 26, A-H08-9): a resource built from an archive a person (or
//! `ever-one deploy --dir`) sends, with no Git host in between.
//!
//! - **Receiving.** `sources.upload` (`POST /v1/sources/resources/{id}/uploads` with JSON) starts
//!   an upload of a declared size and answers where to `PUT` it: a URL presigned by the object
//!   store (up to 500 MiB, straight to storage, then `sources.upload_complete`), or the
//!   platform's own `PUT /v1/sources/uploads/{id}/content` (up to 100 MiB) when the store cannot
//!   presign. The same `POST` with the archive itself as the body (`multipart/form-data` or the
//!   raw bytes, up to 100 MiB) does both at once.
//! - **Validating.** The durable program `sources.upload_validate` reads the archive back,
//!   checks and normalises it ([`crate::archive`]: traversal, links, devices, counts, sizes,
//!   ratios) and keeps `uploads/<workspace>/<upl>.tar.zst` with its SHA-256 (`ready`), or
//!   records the named reason (`refused`). The archive as received is deleted either way.
//! - **Expiring.** `sources.uploads_expire` (hourly) deletes uploads older than 7 days that no
//!   resource's spec names (`p_sources.upload_refs`, mirrored like the bindings).
//!
//! A resource names a ready upload as its source (`{ "kind": "upload", "upload_id": … }`); spec
//! H11's build program asks the `SourceCheckout` slot for it and copies it with
//! `upload_to_file`. Storage keys never leave this module.

pub(crate) mod lease;

use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use async_trait::async_trait;
use axum::body::Bytes;
use ever_one_core::{OneError, WorkspaceId};
use ever_one_plugin_api::{JobHandler, JobOutcome, Schedule};
use ever_one_programs::{Flow, Program, Spec, StepCx, StepError, StepResult};
use ever_one_resources_api::schema::Problem;
use ever_one_resources_api::slots::ResourceSnapshot;
use ever_one_storage_api::Storage;
use ever_one_vcs_api::UploadSource;
use futures_util::{Stream, StreamExt as _};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::Row as _;
use time::OffsetDateTime;
use tokio::io::AsyncWriteExt as _;

use crate::Deps;
use crate::archive::{self, Failure, Limits};
use crate::ops::{Actor, audit, publish, rfc3339_now};
use crate::store::pg;

/// The most a direct upload (through the platform) may send.
pub(crate) const DIRECT_MAX: u64 = 100 << 20;
/// The most a presigned upload (straight to storage) may send.
pub(crate) const PRESIGNED_MAX: u64 = 500 << 20;
/// How long an upload no resource names is kept.
const KEEP: time::Duration = time::Duration::days(7);
/// How long a presigned URL (or the platform's own upload address) stays valid.
const PUT_TTL: Duration = Duration::from_mins(15);
/// The storage prefix this plugin declares.
pub(crate) const STORAGE: &[&str] = &["uploads/"];
/// The job that expires uploads.
pub(crate) const EXPIRE_JOB: &str = "sources.uploads_expire";
/// How many uploads one expiry run takes.
const EXPIRE_BATCH: i64 = 200;

/// An upload row.
#[derive(Debug, Clone)]
pub(crate) struct Upload {
    pub(crate) id: String,
    pub(crate) workspace_id: String,
    pub(crate) resource_id: String,
    pub(crate) status: String,
    pub(crate) via: String,
    pub(crate) declared_bytes: Option<i64>,
    pub(crate) raw_key: Option<String>,
    pub(crate) format: Option<String>,
    pub(crate) size_bytes: Option<i64>,
    pub(crate) sha256: Option<String>,
    pub(crate) entries: Option<i64>,
    pub(crate) content_bytes: Option<i64>,
    pub(crate) stripped: Option<String>,
    pub(crate) storage_key: Option<String>,
    pub(crate) refused_reason: Option<String>,
    pub(crate) created_at: OffsetDateTime,
    pub(crate) ready_at: Option<OffsetDateTime>,
    pub(crate) expires_at: OffsetDateTime,
}

const COLUMNS: &str = "id, workspace_id, resource_id, status, via, declared_bytes, raw_key, format, \
     size_bytes, sha256, entries, content_bytes, stripped, storage_key, refused_reason, created_at, \
     ready_at, expires_at";

fn row(r: &sqlx::postgres::PgRow) -> Result<Upload, OneError> {
    Ok(Upload {
        id: r.try_get("id").map_err(pg)?,
        workspace_id: r.try_get("workspace_id").map_err(pg)?,
        resource_id: r.try_get("resource_id").map_err(pg)?,
        status: r.try_get("status").map_err(pg)?,
        via: r.try_get("via").map_err(pg)?,
        declared_bytes: r.try_get("declared_bytes").map_err(pg)?,
        raw_key: r.try_get("raw_key").map_err(pg)?,
        format: r.try_get("format").map_err(pg)?,
        size_bytes: r.try_get("size_bytes").map_err(pg)?,
        sha256: r.try_get("sha256").map_err(pg)?,
        entries: r.try_get("entries").map_err(pg)?,
        content_bytes: r.try_get("content_bytes").map_err(pg)?,
        stripped: r.try_get("stripped").map_err(pg)?,
        storage_key: r.try_get("storage_key").map_err(pg)?,
        refused_reason: r.try_get("refused_reason").map_err(pg)?,
        created_at: r.try_get("created_at").map_err(pg)?,
        ready_at: r.try_get("ready_at").map_err(pg)?,
        expires_at: r.try_get("expires_at").map_err(pg)?,
    })
}

fn rfc3339(at: OffsetDateTime) -> String {
    at.format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_default()
}

/// What a surface shows of an upload (never a storage key).
pub(crate) fn view(u: &Upload) -> Value {
    json!({
        "id": u.id,
        "resource": u.resource_id,
        "status": u.status,
        "via": u.via,
        "declared_bytes": u.declared_bytes,
        "format": u.format,
        "size_bytes": u.size_bytes,
        "sha256": u.sha256,
        "entries": u.entries,
        "content_bytes": u.content_bytes,
        "stripped": u.stripped,
        "refused_reason": u.refused_reason,
        "created_at": rfc3339(u.created_at),
        "ready_at": u.ready_at.map(rfc3339),
        "expires_at": rfc3339(u.expires_at),
    })
}

/// `uploads/<workspace>/<upl>.<ext>` (keys are lowercase).
fn key(workspace: &str, id: &str, ext: &str) -> String {
    format!(
        "uploads/{}/{}.{ext}",
        workspace.to_lowercase(),
        id.to_lowercase()
    )
}

fn store_of(deps: &Deps) -> Result<Arc<dyn Storage>, OneError> {
    deps.storage
        .pick(crate::MANIFEST.storage, None)
        .ok_or_else(|| OneError::NotConfigured("no file storage is configured".into()))
}

/// One upload of `workspace`.
pub(crate) async fn get(
    deps: &Deps,
    workspace: WorkspaceId,
    id: &str,
) -> Result<Option<Upload>, OneError> {
    let r = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM p_sources.uploads WHERE id = $1 AND workspace_id = $2"
    )))
    .bind(id)
    .bind(workspace.to_string())
    .fetch_optional(&deps.pool)
    .await
    .map_err(pg)?;
    r.as_ref().map(row).transpose()
}

async fn require(deps: &Deps, workspace: WorkspaceId, id: &str) -> Result<Upload, OneError> {
    get(deps, workspace, id)
        .await?
        .ok_or_else(|| OneError::not_found("an upload of this workspace"))
}

/// The resource a person uploads for: in their workspace, not deleted.
async fn resource_of(
    deps: &Deps,
    workspace: WorkspaceId,
    resource: &str,
) -> Result<ResourceSnapshot, OneError> {
    deps.specs
        .get(resource)
        .await?
        .filter(|s| s.workspace == workspace && !s.deleted)
        .ok_or_else(|| OneError::not_found("a resource of this workspace"))
}

/// Writes a new `receiving` row.
async fn insert(
    deps: &Deps,
    actor: &Actor,
    resource: &str,
    via: &str,
    declared: Option<u64>,
) -> Result<Upload, OneError> {
    let id = ever_one_resources_api::ids::new_id("upl");
    let workspace = actor.workspace.to_string();
    let raw = key(&workspace, &id, "raw");
    let declared = declared.map(|d| i64::try_from(d).unwrap_or(i64::MAX));
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    let r = sqlx::query(sqlx::AssertSqlSafe(format!(
        "INSERT INTO p_sources.uploads (id, workspace_id, resource_id, status, via, declared_bytes, \
         raw_key, created_by, expires_at) VALUES ($1, $2, $3, 'receiving', $4, $5, $6, $7, now() + $8) \
         RETURNING {COLUMNS}"
    )))
    .bind(&id)
    .bind(&workspace)
    .bind(resource)
    .bind(via)
    .bind(declared)
    .bind(&raw)
    .bind(
        actor
            .account
            .map_or_else(|| "system".to_owned(), |a| a.to_string()),
    )
    .bind(KEEP)
    .fetch_one(&mut *tx)
    .await
    .map_err(pg)?;
    let upload = row(&r)?;
    audit(
        &mut tx,
        &actor.principal,
        actor.workspace,
        "sources.upload",
        &upload.id,
        json!({ "resource": resource, "via": via, "declared_bytes": declared }),
    )
    .await?;
    tx.commit().await.map_err(pg)?;
    Ok(upload)
}

/// `sources.upload`: starts an upload of `size_bytes` and says where to send it.
pub(crate) async fn start(
    deps: &Deps,
    actor: &Actor,
    resource: &str,
    size_bytes: u64,
) -> Result<Value, OneError> {
    resource_of(deps, actor.workspace, resource).await?;
    if size_bytes == 0 {
        return Err(OneError::invalid(
            "invalid-input: an archive holds at least one byte",
        ));
    }
    if size_bytes > PRESIGNED_MAX {
        return Err(OneError::invalid(format!(
            "too-large: an upload holds at most {} MiB",
            PRESIGNED_MAX >> 20
        )));
    }
    let store = store_of(deps)?;
    let probe = key(&actor.workspace.to_string(), "probe", "raw");
    // A store that presigns takes the bytes itself; one that cannot (a local disk) takes them
    // through the platform, up to the direct limit.
    let presigns = store
        .presign_put(&probe, "application/octet-stream", size_bytes, PUT_TTL)
        .await?
        .is_some();
    if !presigns && size_bytes > DIRECT_MAX {
        return Err(OneError::invalid(format!(
            "too-large: this installation takes at most {} MiB through the platform; larger archives (up to {} MiB) need an object store that presigns uploads",
            DIRECT_MAX >> 20,
            PRESIGNED_MAX >> 20
        )));
    }
    let via = if presigns { "presigned" } else { "direct" };
    let upload = insert(deps, actor, resource, via, Some(size_bytes)).await?;
    let content = format!(
        "{}/v1/sources/uploads/{}/content",
        deps.public_url.0.trim_end_matches('/'),
        upload.id
    );
    let put = if presigns {
        let raw = upload.raw_key.clone().unwrap_or_default();
        let signed = store
            .presign_put(&raw, "application/octet-stream", size_bytes, PUT_TTL)
            .await?
            .ok_or_else(|| OneError::internal("the store stopped presigning"))?;
        json!({ "method": "PUT", "url": signed.url, "headers": signed.headers,
                "expires_in_s": signed.expires_in_s, "then": "complete" })
    } else {
        json!({ "method": "PUT", "url": content,
                "headers": { "content-length": size_bytes.to_string(),
                             "content-type": "application/octet-stream" },
                "expires_in_s": PUT_TTL.as_secs(), "then": "none" })
    };
    Ok(json!({
        "upload": view(&upload),
        "put": put,
        "complete": format!("/v1/sources/uploads/{}/complete", upload.id),
    }))
}

/// Starts a direct upload whose size is not declared (the one-shot `POST` with the archive).
pub(crate) async fn start_direct(
    deps: &Deps,
    actor: &Actor,
    resource: &str,
) -> Result<Upload, OneError> {
    resource_of(deps, actor.workspace, resource).await?;
    store_of(deps)?;
    insert(deps, actor, resource, "direct", None).await
}

/// The temporary folder of one upload's work.
fn scratch(id: &str) -> Result<PathBuf, OneError> {
    let dir = std::env::temp_dir().join("one-sources").join(format!(
        "{}-{}",
        id.to_lowercase(),
        ulid::Ulid::new()
    ));
    std::fs::create_dir_all(&dir).map_err(|e| OneError::internal(format!("scratch: {e}")))?;
    Ok(dir)
}

/// Receives a direct upload's bytes, at most `limit` (and the declared size, when one was), and
/// starts validating it.
pub(crate) async fn receive<S, E>(
    deps: &Deps,
    actor: &Actor,
    id: &str,
    mut body: S,
    limit: u64,
) -> Result<Value, OneError>
where
    S: Stream<Item = Result<Bytes, E>> + Unpin,
    E: std::fmt::Display,
{
    let upload = require(deps, actor.workspace, id).await?;
    if upload.status != "receiving" || upload.via != "direct" {
        return Err(OneError::Conflict(format!(
            "not-uploadable: the upload is {} ({}); start another",
            upload.status, upload.via
        )));
    }
    let declared = upload.declared_bytes.and_then(|d| u64::try_from(d).ok());
    let cap = declared.map_or(limit, |d| d.min(limit));
    let dir = scratch(id)?;
    let path = dir.join("raw");
    let result = async {
        let mut file = tokio::fs::File::create(&path)
            .await
            .map_err(|e| OneError::internal(format!("scratch: {e}")))?;
        let mut written = 0u64;
        while let Some(chunk) = body.next().await {
            let chunk = chunk.map_err(|e| OneError::invalid(format!("invalid-input: {e}")))?;
            written += chunk.len() as u64;
            if written > cap {
                return Err(OneError::invalid(format!(
                    "too-large: at most {cap} bytes through the platform for this upload"
                )));
            }
            file.write_all(&chunk)
                .await
                .map_err(|e| OneError::internal(format!("scratch: {e}")))?;
        }
        file.flush()
            .await
            .map_err(|e| OneError::internal(format!("scratch: {e}")))?;
        if written == 0 {
            return Err(OneError::invalid("invalid-input: the body is empty"));
        }
        if declared.is_some_and(|d| d != written) {
            return Err(OneError::invalid(format!(
                "size-mismatch: {written} bytes arrived, {} were declared",
                declared.unwrap_or_default()
            )));
        }
        let raw = upload.raw_key.clone().unwrap_or_default();
        store_of(deps)?
            .put_file(&raw, &path, "application/octet-stream")
            .await?;
        Ok(())
    }
    .await;
    let _ = tokio::fs::remove_dir_all(&dir).await;
    result?;
    validating(deps, actor.workspace, &upload).await
}

/// `sources.upload_complete`: a presigned upload's bytes are in storage; validate them.
pub(crate) async fn complete(deps: &Deps, actor: &Actor, id: &str) -> Result<Value, OneError> {
    let upload = require(deps, actor.workspace, id).await?;
    if upload.status != "receiving" {
        // Completing twice changes nothing.
        return Ok(view(&upload));
    }
    if upload.via == "direct" {
        return Err(OneError::Conflict(
            "upload-missing: PUT the archive to this upload's content address first".into(),
        ));
    }
    let raw = upload.raw_key.clone().unwrap_or_default();
    let size = store_of(deps)?.size(&raw).await?;
    let declared = upload.declared_bytes.and_then(|d| u64::try_from(d).ok());
    match size {
        None => Err(OneError::Conflict(
            "upload-missing: nothing has been uploaded to the presigned address yet".into(),
        )),
        Some(n) if Some(n) != declared => Err(OneError::invalid(format!(
            "size-mismatch: {n} bytes arrived, {} were declared",
            declared.unwrap_or_default()
        ))),
        Some(_) => validating(deps, actor.workspace, &upload).await,
    }
}

/// Moves an upload to `validating` and starts its program, in one transaction.
async fn validating(
    deps: &Deps,
    workspace: WorkspaceId,
    upload: &Upload,
) -> Result<Value, OneError> {
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    let r = sqlx::query(sqlx::AssertSqlSafe(format!(
        "UPDATE p_sources.uploads SET status = 'validating' WHERE id = $1 AND status = 'receiving' \
         RETURNING {COLUMNS}"
    )))
    .bind(&upload.id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(pg)?;
    let Some(r) = r else {
        // Someone else completed it meanwhile.
        tx.rollback().await.map_err(pg)?;
        return Ok(view(&require(deps, workspace, &upload.id).await?));
    };
    let moved = row(&r)?;
    if let Some(programs) = &deps.programs {
        programs
            .start::<Validate>(
                &mut tx,
                Some(&upload.id),
                &ValidateState {
                    workspace: workspace.to_string(),
                    upload: upload.id.clone(),
                },
                ever_one_programs::StartOptions {
                    workspace: Some(workspace),
                    created_by: Some("system".into()),
                    on_conflict: None,
                },
            )
            .await?;
    }
    tx.commit().await.map_err(pg)?;
    Ok(view(&moved))
}

/// `sources.upload_get`.
pub(crate) async fn show(deps: &Deps, workspace: WorkspaceId, id: &str) -> Result<Value, OneError> {
    Ok(view(&require(deps, workspace, id).await?))
}

/// `sources.uploads`: a resource's latest uploads.
pub(crate) async fn list(
    deps: &Deps,
    workspace: WorkspaceId,
    resource: &str,
) -> Result<Value, OneError> {
    resource_of(deps, workspace, resource).await?;
    let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM p_sources.uploads WHERE resource_id = $1 AND workspace_id = $2 \
         ORDER BY created_at DESC, id DESC LIMIT 20"
    )))
    .bind(resource)
    .bind(workspace.to_string())
    .fetch_all(&deps.pool)
    .await
    .map_err(pg)?;
    let uploads: Result<Vec<Value>, OneError> =
        rows.iter().map(|r| row(r).map(|u| view(&u))).collect();
    Ok(json!({ "uploads": uploads? }))
}

/// The program's state: ids only.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ValidateState {
    pub(crate) workspace: String,
    pub(crate) upload: String,
}

/// `sources.upload_validate`.
#[derive(Clone)]
pub(crate) struct Validate(pub(crate) Arc<OnceLock<Deps>>);

#[async_trait]
impl Program for Validate {
    const KIND: &'static str = "sources.upload_validate";
    type State = ValidateState;

    fn spec(&self) -> Spec {
        Spec {
            max_attempts: 4,
            hard_deadline: Some(Duration::from_secs(3600)),
            ..Spec::DEFAULT
        }
    }

    async fn step(&self, cx: &mut StepCx<'_>, state: &mut ValidateState) -> StepResult {
        let deps = self
            .0
            .get()
            .ok_or_else(|| StepError::transient("the sources plugin is not started"))?;
        match cx.label() {
            "start" => {
                let outcome = validate(deps, state).await?;
                Flow::done(&outcome)
            }
            other => Err(StepError::permanent(format!(
                "sources.upload_validate has no step `{other}`"
            ))),
        }
    }
}

async fn validate(deps: &Deps, state: &ValidateState) -> Result<Value, StepError> {
    let workspace: WorkspaceId = state
        .workspace
        .parse()
        .map_err(|_| StepError::permanent("the program's workspace is not a workspace id"))?;
    let Some(upload) = get(deps, workspace, &state.upload).await? else {
        return Ok(json!({ "gone": true }));
    };
    if upload.status != "validating" {
        return Ok(json!({ "status": upload.status }));
    }
    let store = store_of(deps)?;
    let raw_key = upload.raw_key.clone().unwrap_or_default();
    let dir = scratch(&upload.id)?;
    let outcome = validate_in(deps, &store, &upload, &raw_key, &dir).await;
    let _ = tokio::fs::remove_dir_all(&dir).await;
    let outcome = outcome?;
    // The archive as received is not kept, whatever the outcome.
    if let Err(e) = store.delete(&raw_key).await {
        tracing::warn!(upload = %upload.id, error = %e, "sources: an upload's raw archive was not deleted");
    }
    Ok(outcome)
}

async fn validate_in(
    deps: &Deps,
    store: &Arc<dyn Storage>,
    upload: &Upload,
    raw_key: &str,
    dir: &Path,
) -> Result<Value, StepError> {
    let raw = dir.join("raw");
    let out = dir.join("out.tar.zst");
    if store.get_file(raw_key, &raw).await?.is_none() {
        refuse(
            deps,
            upload,
            "upload-missing",
            "the archive is not in storage",
        )
        .await?;
        return Ok(json!({ "status": "refused", "reason": "upload-missing" }));
    }
    let (raw_path, out_path) = (raw.clone(), out.clone());
    let normalised = tokio::task::spawn_blocking(move || {
        archive::normalise(&raw_path, &out_path, &Limits::SPEC)
    })
    .await
    .map_err(|_| StepError::transient("the archive check stopped"))?;
    match normalised {
        Ok(n) => {
            let final_key = key(&upload.workspace_id, &upload.id, "tar.zst");
            store.put_file(&final_key, &out, "application/zstd").await?;
            let to_i64 = |v: u64| i64::try_from(v).unwrap_or(i64::MAX);
            let mut tx = deps.pool.begin().await?;
            sqlx::query(
                "UPDATE p_sources.uploads SET status = 'ready', format = $2, size_bytes = $3, \
                 sha256 = $4, entries = $5, content_bytes = $6, stripped = $7, storage_key = $8, \
                 raw_key = NULL, ready_at = now() WHERE id = $1 AND status = 'validating'",
            )
            .bind(&upload.id)
            .bind(n.format.as_str())
            .bind(to_i64(n.size_bytes))
            .bind(&n.sha256)
            .bind(to_i64(n.entries))
            .bind(to_i64(n.content_bytes))
            .bind(&n.stripped)
            .bind(&final_key)
            .execute(&mut *tx)
            .await?;
            publish_status(&mut tx, upload, "ready").await?;
            tx.commit().await?;
            Ok(json!({ "status": "ready", "sha256": n.sha256, "entries": n.entries }))
        }
        Err(Failure::Refused(r)) => {
            refuse(deps, upload, r.reason, &r.detail).await?;
            Ok(json!({ "status": "refused", "reason": r.reason }))
        }
        Err(Failure::Io(e)) => Err(StepError::transient(format!(
            "the local disk failed while checking the archive: {e}"
        ))),
    }
}

async fn refuse(deps: &Deps, upload: &Upload, reason: &str, detail: &str) -> Result<(), OneError> {
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    sqlx::query(
        "UPDATE p_sources.uploads SET status = 'refused', refused_reason = $2, raw_key = NULL \
         WHERE id = $1 AND status = 'validating'",
    )
    .bind(&upload.id)
    .bind(format!("{reason}: {detail}"))
    .execute(&mut *tx)
    .await
    .map_err(pg)?;
    publish_status(&mut tx, upload, "refused").await?;
    tx.commit().await.map_err(pg)?;
    Ok(())
}

async fn publish_status(
    tx: &mut sqlx::PgConnection,
    upload: &Upload,
    status: &str,
) -> Result<(), OneError> {
    let workspace: WorkspaceId = upload
        .workspace_id
        .parse()
        .map_err(|_| OneError::internal("an upload's workspace is not a workspace id"))?;
    publish(
        tx,
        workspace,
        &format!("upload.{status}"),
        json!({ "id": upload.id, "resource_id": upload.resource_id, "status": status,
                "at": rfc3339_now() }),
    )
    .await
}

/// The expiry schedule.
pub(crate) fn schedule() -> Schedule {
    Schedule {
        kind: EXPIRE_JOB,
        every: Duration::from_secs(3600),
        payload: Value::Null,
    }
}

/// The handler of `sources.uploads_expire`.
pub(crate) struct Expire(pub(crate) Deps);

#[async_trait]
impl JobHandler for Expire {
    fn kind(&self) -> &'static str {
        EXPIRE_JOB
    }

    async fn run(&self, _payload: Value) -> JobOutcome {
        match expire_due(&self.0).await {
            Ok(_) => JobOutcome::Done,
            Err(e) => e.into(),
        }
    }
}

/// Expires the uploads past their time that no resource names; how many.
///
/// # Errors
/// Storage failures (the job retries).
pub(crate) async fn expire_due(deps: &Deps) -> Result<usize, OneError> {
    let rows = sqlx::query(
        "WITH due AS (
             SELECT id, raw_key, storage_key FROM p_sources.uploads x
              WHERE x.status <> 'expired' AND x.expires_at < now()
                AND NOT EXISTS (SELECT 1 FROM p_sources.upload_refs r WHERE r.upload_id = x.id)
              ORDER BY x.expires_at LIMIT $1 FOR UPDATE SKIP LOCKED)
         UPDATE p_sources.uploads u SET status = 'expired', raw_key = NULL, storage_key = NULL
           FROM due WHERE u.id = due.id
         RETURNING u.id, due.raw_key, due.storage_key",
    )
    .bind(EXPIRE_BATCH)
    .fetch_all(&deps.pool)
    .await
    .map_err(pg)?;
    if rows.is_empty() {
        return Ok(0);
    }
    let store = store_of(deps)?;
    for r in &rows {
        for column in ["raw_key", "storage_key"] {
            let key: Option<String> = r.try_get(column).map_err(pg)?;
            if let Some(key) = key
                && let Err(e) = store.delete(&key).await
            {
                let id: String = r.try_get("id").map_err(pg)?;
                tracing::warn!(upload = %id, error = %e, "sources: an expired upload was not deleted from storage");
            }
        }
    }
    Ok(rows.len())
}

/// The upload id a spec's source names, when it is an upload.
pub(crate) fn upload_of(spec: &Value) -> Option<&str> {
    let block = spec.get(ever_one_resources_api::source::FIELD)?;
    (block.get("kind").and_then(Value::as_str) == Some("upload"))
        .then(|| block.get("upload_id").and_then(Value::as_str))
        .flatten()
}

/// The spec check of an upload source: an upload of this workspace that was not refused and has
/// not expired.
pub(crate) async fn check_spec(
    deps: &Deps,
    workspace: WorkspaceId,
    spec: &Value,
) -> Result<Vec<Problem>, OneError> {
    let Some(id) = upload_of(spec) else {
        return Ok(Vec::new());
    };
    let here = "/source/upload_id";
    Ok(match get(deps, workspace, id).await? {
        None => vec![Problem::new(
            here,
            "is not an upload of this workspace (sources.uploads lists a resource's)",
        )],
        Some(u) if u.status == "refused" => vec![Problem::new(
            here,
            format!(
                "was refused: {}",
                u.refused_reason.as_deref().unwrap_or("the archive")
            ),
        )],
        Some(u) if u.status == "expired" => {
            vec![Problem::new(here, "has expired: upload the archive again")]
        }
        Some(_) => Vec::new(),
    })
}

/// Brings `p_sources.upload_refs` in line with a resource's spec (a tombstone keeps its
/// reference, so a restored resource still has its upload).
pub(crate) async fn mirror_ref(
    deps: &Deps,
    workspace: WorkspaceId,
    resource: &str,
    snapshot: Option<&ResourceSnapshot>,
) -> Result<(), OneError> {
    let named = snapshot
        .filter(|s| s.workspace == workspace)
        .and_then(|s| upload_of(&s.spec));
    match named {
        Some(upload) => {
            sqlx::query(
                "INSERT INTO p_sources.upload_refs (resource_id, workspace_id, upload_id) \
                 VALUES ($1, $2, $3) ON CONFLICT (resource_id) DO UPDATE \
                 SET upload_id = EXCLUDED.upload_id, updated_at = now()",
            )
            .bind(resource)
            .bind(workspace.to_string())
            .bind(upload)
            .execute(&deps.pool)
            .await
            .map_err(pg)?;
        }
        None => {
            sqlx::query("DELETE FROM p_sources.upload_refs WHERE resource_id = $1")
                .bind(resource)
                .execute(&deps.pool)
                .await
                .map_err(pg)?;
        }
    }
    Ok(())
}

/// What an upload source builds from.
pub(crate) async fn build_source(
    deps: &Deps,
    workspace: WorkspaceId,
    resource_id: &str,
    upload_id: &str,
) -> Result<UploadSource, OneError> {
    let u = require(deps, workspace, upload_id).await?;
    if u.status != "ready" {
        return Err(OneError::Conflict(format!(
            "upload-not-ready: the upload is {}{}",
            u.status,
            u.refused_reason
                .as_deref()
                .map(|r| format!(" ({r})"))
                .unwrap_or_default()
        )));
    }
    let n = |v: Option<i64>| v.and_then(|v| u64::try_from(v).ok()).unwrap_or_default();
    Ok(UploadSource {
        resource_id: resource_id.to_owned(),
        upload_id: u.id.clone(),
        sha256: u.sha256.clone().unwrap_or_default(),
        size_bytes: n(u.size_bytes),
        entries: n(u.entries),
    })
}

/// Copies a ready upload into a local file.
pub(crate) async fn to_file(
    deps: &Deps,
    workspace: WorkspaceId,
    upload_id: &str,
    target: &Path,
) -> Result<u64, OneError> {
    let u = require(deps, workspace, upload_id).await?;
    let (Some(key), "ready") = (u.storage_key.as_deref(), u.status.as_str()) else {
        return Err(OneError::Conflict(format!(
            "upload-not-ready: the upload is {}",
            u.status
        )));
    };
    store_of(deps)?
        .get_file(key, target)
        .await?
        .ok_or_else(|| OneError::internal("a ready upload is missing from storage"))
}

#[cfg(test)]
mod tests {
    use super::{key, upload_of};
    use serde_json::json;

    #[test]
    fn keys_are_lowercase_and_under_the_declared_prefix() {
        let k = key("ws_01HZY", "upl_01HZYABC", "tar.zst");
        assert_eq!(k, "uploads/ws_01hzy/upl_01hzyabc.tar.zst");
        assert!(ever_one_storage_api::valid_key(&k));
        assert!(k.starts_with(super::STORAGE[0]));
    }

    #[test]
    fn only_upload_sources_name_an_upload() {
        assert_eq!(
            upload_of(&json!({ "source": { "kind": "upload", "upload_id": "upl_1" } })),
            Some("upl_1")
        );
        assert_eq!(upload_of(&json!({ "source": { "kind": "git" } })), None);
        assert_eq!(upload_of(&json!({})), None);
    }
}
