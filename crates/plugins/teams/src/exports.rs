//! A team's scheduled audit export (spec 044 / H23 decision 24, A-H23-11).
//!
//! Once a team creates its export, every UTC day that has ended is written once, after 02:00 UTC
//! (the job runs every hour and writes what is due, at most a week at a time):
//!
//! - `audit/<team>/<day>.jsonl.zst`: every row of that day, oldest first, one JSON object a line
//!   exactly as the log reads it back (the streamed export's rows for the same day), compressed;
//! - `audit/<team>/<day>.manifest.json`: `{count, sha256, previous_manifest_sha256, …}`, where
//!   `sha256` is the object's and `previous_manifest_sha256` the hash of the day before's manifest.
//!
//! The manifests form a chain: an edited object no longer matches its manifest, and a deleted or
//! edited day breaks the next day's link, which `…:verify` reports. Objects are written once: a
//! day whose manifest exists is never written again. A failed run keeps the error on the
//! export, tells the team's owners and admins the first time (`audit.export_failed`), and the next
//! hourly run tries again.
//!
//! The destination is the installation's object store (`{"kind": "platform"}`) or the team's
//! own S3-compatible bucket (`{"kind": "s3", …}`): its secret access key is sealed under the
//! export's row and never shown again, and the bucket is reached only at public addresses.
//! Creating an export (or rotating its keys) writes `audit/<team>/check.json` there first, so a
//! wrong key or an unreachable bucket is refused at once rather than on the first night.

use std::sync::Arc;

use async_trait::async_trait;
use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use ever_one_audit::{Entry, RECORDED_COLUMNS};
use ever_one_core::{Authorizer as _, OneError, PendingEvent, Principal, WorkspaceId};
use ever_one_crypto::Sealer;
use ever_one_db::{OutboxWriter, PgPool};
use ever_one_http_api::{ApiError, ApiResult, CurrentPrincipal};
use ever_one_plugin_api::{Action, ActionContext, JobHandler, JobOutcome};
use ever_one_storage_api::{Bucket, Storage, Storages};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::{PgConnection, Row as _};
use time::{Date, Duration, OffsetDateTime, Time};

use crate::{Deps, db, pg, team_id};

/// The job that writes what is due.
pub(crate) const JOB: &str = "teams.audit_export";

/// The core token that manages exports (decision 29).
const EXPORT: &str = "audit:export";

/// The hour (UTC) after which the day before is written.
const AFTER_HOUR: u8 = 2;

/// The most days one run writes (a team whose export stood still catches up a week a run).
const DAYS_PER_RUN: i64 = 7;

/// Rows read at a time.
const PAGE: i64 = 1_000;

/// The manifest format's version.
const MANIFEST_VERSION: u32 = 1;

/// Where an export's files go.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase", deny_unknown_fields)]
pub(crate) enum Destination {
    /// The installation's object store, under `audit/<team>/`.
    Platform,
    /// The team's own S3-compatible bucket, under `<prefix>audit/<team>/`.
    S3(BucketPlace),
}

/// A team's bucket. Its secret is taken in, sealed apart from the row, and never written out:
/// the stored destination and every answer leave it out.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct BucketPlace {
    endpoint: String,
    region: String,
    bucket: String,
    /// Prepended to every key; empty, or ending with `/`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    prefix: String,
    #[serde(default)]
    path_style: bool,
    access_key_id: String,
    #[serde(default, skip_serializing)]
    secret_access_key: Option<Secret>,
}

/// A secret as it comes in: never serialized, never printed.
#[derive(Clone, PartialEq, Eq, Deserialize)]
#[serde(transparent)]
pub(crate) struct Secret(String);

impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("<secret>")
    }
}

impl BucketPlace {
    /// What a bucket's fields must be: an endpoint, a region and a bucket of sane length, a
    /// prefix of key characters ending with `/`, and an access key id.
    fn check(&self) -> Result<(), OneError> {
        let short = |v: &str, max: usize| !v.trim().is_empty() && v.len() <= max;
        if !(short(&self.endpoint, 2048)
            && short(&self.region, 64)
            && short(&self.bucket, 63)
            && short(&self.access_key_id, 256))
        {
            return Err(OneError::invalid(
                "an s3 destination needs its endpoint, region, bucket and access key id",
            ));
        }
        let prefix_ok = self.prefix.is_empty()
            || (self.prefix.ends_with('/')
                && ever_one_storage_api::valid_key(&format!("{}x", self.prefix)));
        if !prefix_ok {
            return Err(OneError::invalid(
                "a bucket prefix is lowercase key characters ending with `/`",
            ));
        }
        Ok(())
    }

    fn bucket(&self, secret: String, allow_private: bool) -> Bucket {
        Bucket {
            endpoint: self.endpoint.clone(),
            region: self.region.clone(),
            bucket: self.bucket.clone(),
            prefix: self.prefix.clone(),
            path_style: self.path_style,
            access_key: self.access_key_id.clone(),
            secret_key: secret,
            allow_private,
        }
    }
}

/// The data a bucket's secret is sealed under: its export's row (so a sealed value copied to
/// another row does not open).
/// The AAD a bucket's secret is sealed under; [`SECRET_COLUMN`]'s template must name the same.
fn secret_aad(workspace: WorkspaceId, id: &str) -> String {
    format!("teams.audit_export:{workspace}:{id}")
}

/// The sealed bucket secrets, so `ever-one reseal` moves them to the current key.
pub(crate) const SECRET_COLUMN: ever_one_plugin_api::SealedColumn =
    ever_one_plugin_api::SealedColumn {
        table: "p_teams.audit_exports",
        column: "secret_sealed",
        key: &["id"],
        aad: "teams.audit_export:{workspace_id}:{id}",
        seals_plain: false,
    };

/// What opens an export's destination.
#[derive(Clone)]
pub(crate) struct Places {
    storages: Storages,
    sealer: Arc<Sealer>,
    /// The installation answers on loopback (development and tests): a bucket may then be at a
    /// private address.
    loopback: bool,
}

impl Places {
    pub(crate) fn of(deps: &Deps) -> Self {
        Self {
            storages: deps.storages.clone(),
            sealer: deps.sealer.clone(),
            loopback: deps.loopback,
        }
    }

    /// The store an export writes to: the installation's, or the team's bucket opened with its
    /// secret (the one just given, else the sealed one unsealed).
    fn open(
        &self,
        workspace: WorkspaceId,
        id: &str,
        destination: &Destination,
        sealed: Option<&str>,
    ) -> Result<Arc<dyn Storage>, OneError> {
        match destination {
            Destination::Platform => store(&self.storages),
            Destination::S3(place) => {
                let secret = match (&place.secret_access_key, sealed) {
                    (Some(Secret(plain)), _) => plain.clone(),
                    (None, Some(sealed)) => self
                        .sealer
                        .open_str(sealed, &secret_aad(workspace, id))
                        .map_err(|_| internal("the bucket's secret", "it does not open"))?,
                    (None, None) => {
                        return Err(OneError::invalid("an s3 destination needs its secret"));
                    }
                };
                self.storages.open(
                    crate::MANIFEST.storage,
                    &place.bucket(secret, self.loopback),
                )
            }
        }
    }

    fn seal(&self, workspace: WorkspaceId, id: &str, secret: &str) -> Result<String, OneError> {
        self.sealer
            .seal_str(secret, &secret_aad(workspace, id))
            .map_err(|e| internal("seal", e))
    }
}

/// Writes `audit/<team>/check.json` to `store`, so a destination that cannot be written to is
/// refused when it is named.
async fn check_writes(
    store: &dyn Storage,
    workspace: WorkspaceId,
    id: &str,
) -> Result<(), OneError> {
    let body = json!({ "export": id, "checked_at": OffsetDateTime::now_utc().unix_timestamp() });
    store
        .put(
            &format!("{}check.json", prefix(workspace)),
            body.to_string().into_bytes(),
            "application/json",
        )
        .await
        .map(|_| ())
        .map_err(|e| OneError::invalid(format!("the destination cannot be written to: {e}")))
}

/// One day's manifest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Manifest {
    pub(crate) version: u32,
    pub(crate) workspace: String,
    pub(crate) day: String,
    pub(crate) object: String,
    pub(crate) count: u64,
    pub(crate) sha256: String,
    pub(crate) previous_manifest_sha256: Option<String>,
    pub(crate) first_id: Option<String>,
    pub(crate) last_id: Option<String>,
}

/// An export, as the API shows it.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct ExportView {
    id: String,
    destination: Value,
    format: String,
    created_by: String,
    #[serde(with = "time::serde::rfc3339")]
    created_at: OffsetDateTime,
    first_day: Option<String>,
    last_day: Option<String>,
    last_manifest_sha256: Option<String>,
    #[serde(with = "time::serde::rfc3339::option")]
    last_run_at: Option<OffsetDateTime>,
    last_error: Option<String>,
}

const VIEW_COLUMNS: &str = "id, destination, format, created_by, created_at, first_day, last_day, \
     last_manifest_sha256, last_run_at, last_error";

fn view(row: &sqlx::postgres::PgRow) -> Result<ExportView, sqlx::Error> {
    Ok(ExportView {
        id: row.try_get("id")?,
        destination: row.try_get("destination")?,
        format: row.try_get("format")?,
        created_by: row.try_get("created_by")?,
        created_at: row.try_get("created_at")?,
        first_day: row.try_get::<Option<Date>, _>("first_day")?.map(day_text),
        last_day: row.try_get::<Option<Date>, _>("last_day")?.map(day_text),
        last_manifest_sha256: row.try_get("last_manifest_sha256")?,
        last_run_at: row.try_get("last_run_at")?,
        last_error: row.try_get("last_error")?,
    })
}

/// `YYYY-MM-DD`.
pub(crate) fn day_text(day: Date) -> String {
    format!(
        "{:04}-{:02}-{:02}",
        day.year(),
        u8::from(day.month()),
        day.day()
    )
}

fn day_of(field: &str, text: &str) -> Result<Date, OneError> {
    Date::parse(
        text.trim(),
        time::macros::format_description!("[year]-[month]-[day]"),
    )
    .map_err(|_| OneError::invalid(format!("`{field}` is a day, YYYY-MM-DD")))
}

/// The keys of `workspace`'s files: under `audit/<team>/` (keys are lowercase).
fn prefix(workspace: WorkspaceId) -> String {
    format!("audit/{}/", workspace.to_string().to_lowercase())
}

pub(crate) fn object_key(workspace: WorkspaceId, day: Date) -> String {
    format!("{}{}.jsonl.zst", prefix(workspace), day_text(day))
}

pub(crate) fn manifest_key(workspace: WorkspaceId, day: Date) -> String {
    format!("{}{}.manifest.json", prefix(workspace), day_text(day))
}

/// The last day that has ended and is due at `now`: yesterday from 02:00 UTC, the day before
/// until then.
pub(crate) fn due_day(now: OffsetDateTime) -> Date {
    let now = now.to_offset(time::UtcOffset::UTC);
    let back = if now.hour() >= AFTER_HOUR { 1 } else { 2 };
    now.date() - Duration::days(back)
}

/// The days a run writes: after `last` (or just `until` on the first run) up to `until`, at most
/// [`DAYS_PER_RUN`].
pub(crate) fn days_to_write(last: Option<Date>, until: Date) -> Vec<Date> {
    let mut day = last.map_or(until, |last| last + Duration::days(1));
    let mut days = Vec::new();
    while day <= until && i64::try_from(days.len()).unwrap_or(i64::MAX) < DAYS_PER_RUN {
        days.push(day);
        day += Duration::days(1);
    }
    days
}

fn sha256_hex(bytes: &[u8]) -> String {
    ever_one_crypto::sigv4::sha256_hex(bytes)
}

fn internal(context: &str, e: impl std::fmt::Display) -> OneError {
    OneError::internal(format!("audit export: {context}: {e}"))
}

/// Writes `day`'s object and manifest for `workspace` into `store`, chained to `previous` (the
/// day before's manifest hash). Answers the manifest and its own hash. A day whose manifest
/// exists is refused. The rows are read on `conn`, the run's own connection (a second
/// one could wait on a pool the run already holds).
pub(crate) async fn write_day(
    conn: &mut PgConnection,
    store: &dyn Storage,
    workspace: WorkspaceId,
    day: Date,
    previous: Option<String>,
) -> Result<(Manifest, String), OneError> {
    let manifest_at = manifest_key(workspace, day);
    if store.size(&manifest_at).await?.is_some() {
        return Err(OneError::conflict(format!(
            "{} is already exported; days are written once",
            day_text(day)
        )));
    }
    let start = day.with_time(Time::MIDNIGHT).assume_utc();
    let end = start + Duration::days(1);
    // The day's lines go to a file, so a busy day is never held in memory twice.
    let dir = std::env::temp_dir().join(format!("one-audit-{}", ulid::Ulid::new()));
    tokio::fs::create_dir_all(&dir)
        .await
        .map_err(|e| internal("temporary file", e))?;
    let raw = dir.join("day.jsonl");
    let written = lines_to_file(conn, workspace, (start, end), &raw).await;
    let compressed = if written.is_ok() {
        compress(raw).await
    } else {
        Ok(Vec::new())
    };
    let _ = tokio::fs::remove_dir_all(&dir).await;
    let (count, first_id, last_id) = written?;
    let compressed = compressed?;
    let object = object_key(workspace, day);
    let manifest = Manifest {
        version: MANIFEST_VERSION,
        workspace: workspace.to_string(),
        day: day_text(day),
        object: object.clone(),
        count,
        sha256: sha256_hex(&compressed),
        previous_manifest_sha256: previous,
        first_id,
        last_id,
    };
    store.put(&object, compressed, "application/zstd").await?;
    let bytes = serde_json::to_vec_pretty(&manifest).map_err(|e| internal("manifest", e))?;
    let hash = sha256_hex(&bytes);
    store.put(&manifest_at, bytes, "application/json").await?;
    Ok((manifest, hash))
}

/// The zstd of the file at `raw` (on a blocking thread).
async fn compress(raw: std::path::PathBuf) -> Result<Vec<u8>, OneError> {
    tokio::task::spawn_blocking(move || {
        std::fs::File::open(raw).map(|file| {
            ruzstd::encoding::compress_to_vec(
                std::io::BufReader::new(file),
                ruzstd::encoding::CompressionLevel::Fastest,
            )
        })
    })
    .await
    .map_err(|e| internal("compress", e))?
    .map_err(|e| internal("compress", e))
}

/// What a day's file holds: its count, first and last id.
type Found = (u64, Option<String>, Option<String>);

/// Writes the rows of `workspace` in `[start, end)` to `path` as JSON lines, oldest first.
async fn lines_to_file(
    conn: &mut PgConnection,
    workspace: WorkspaceId,
    (start, end): (OffsetDateTime, OffsetDateTime),
    path: &std::path::Path,
) -> Result<Found, OneError> {
    use tokio::io::AsyncWriteExt as _;
    let mut file = tokio::fs::File::create(path)
        .await
        .map_err(|e| internal("temporary file", e))?;
    let (mut count, mut first, mut after) = (0u64, None::<String>, None::<String>);
    loop {
        let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {RECORDED_COLUMNS} FROM one_audit
              WHERE workspace_id = $1 AND at >= $2 AND at < $3 AND ($4::text IS NULL OR id > $4)
              ORDER BY id ASC LIMIT $5"
        )))
        .bind(workspace.to_string())
        .bind(start)
        .bind(end)
        .bind(after.as_deref())
        .bind(PAGE)
        .fetch_all(&mut *conn)
        .await
        .map_err(|e| internal("read", e))?;
        let mut text = Vec::new();
        for row in &rows {
            let recorded = ever_one_audit::recorded(row).map_err(OneError::from)?;
            serde_json::to_writer(&mut text, &recorded).map_err(|e| internal("line", e))?;
            text.push(b'\n');
            if first.is_none() {
                first = Some(recorded.id.clone());
            }
            after = Some(recorded.id);
            count += 1;
        }
        file.write_all(&text)
            .await
            .map_err(|e| internal("temporary file", e))?;
        if i64::try_from(rows.len()).unwrap_or(i64::MAX) < PAGE {
            break;
        }
    }
    file.flush()
        .await
        .map_err(|e| internal("temporary file", e))?;
    Ok((count, first, after))
}

/// What a run wrote.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct Run {
    written: Vec<Manifest>,
    error: Option<String>,
}

/// One export's row, locked for its run.
struct Locked {
    id: String,
    workspace: WorkspaceId,
    destination: Destination,
    secret_sealed: Option<String>,
    first_day: Option<Date>,
    last_day: Option<Date>,
    last_manifest: Option<String>,
    last_error: Option<String>,
}

fn locked(row: &sqlx::postgres::PgRow) -> Result<Locked, OneError> {
    let workspace: String = row
        .try_get("workspace_id")
        .map_err(|e| internal("row", e))?;
    let destination: Value = row.try_get("destination").map_err(|e| internal("row", e))?;
    Ok(Locked {
        id: row.try_get("id").map_err(|e| internal("row", e))?,
        workspace: workspace
            .parse()
            .map_err(|_| internal("row", "a bad team id"))?,
        destination: serde_json::from_value(destination).map_err(|e| internal("destination", e))?,
        secret_sealed: row
            .try_get("secret_sealed")
            .map_err(|e| internal("row", e))?,
        first_day: row.try_get("first_day").map_err(|e| internal("row", e))?,
        last_day: row.try_get("last_day").map_err(|e| internal("row", e))?,
        last_manifest: row
            .try_get("last_manifest_sha256")
            .map_err(|e| internal("row", e))?,
        last_error: row.try_get("last_error").map_err(|e| internal("row", e))?,
    })
}

/// Writes the export's due days up to `until`, on its locked row (inside `tx`), as `actor`.
/// Each day written is audited as `audit.exported`; a failure is kept on the export, and the
/// team's owners and admins are told when the export was not failing before.
async fn run_locked(
    tx: &mut PgConnection,
    places: &Places,
    export: &Locked,
    until: Date,
    actor: &Principal,
) -> Result<Run, OneError> {
    let mut previous = export.last_manifest.clone();
    let mut first_day = export.first_day;
    let mut written = Vec::new();
    let (store, mut error) = match places.open(
        export.workspace,
        &export.id,
        &export.destination,
        export.secret_sealed.as_deref(),
    ) {
        Ok(store) => (Some(store), None),
        Err(e) => (None, Some(format!("the destination: {e}"))),
    };
    let days = if store.is_some() {
        days_to_write(export.last_day, until)
    } else {
        Vec::new()
    };
    for day in days {
        let Some(store) = store.as_deref() else { break };
        match write_day(tx, store, export.workspace, day, previous.clone()).await {
            Ok((manifest, hash)) => {
                first_day.get_or_insert(day);
                sqlx::query(
                    "UPDATE p_teams.audit_exports
                        SET first_day = $2, last_day = $3, last_manifest_sha256 = $4,
                            last_run_at = now(), last_error = NULL
                      WHERE id = $1",
                )
                .bind(&export.id)
                .bind(first_day)
                .bind(day)
                .bind(&hash)
                .execute(&mut *tx)
                .await
                .map_err(|e| internal("save", e))?;
                ever_one_audit::record(
                    tx,
                    &Entry::new(actor, "audit.exported")
                        .in_workspace(export.workspace)
                        .source("schedule")
                        .target(export.id.clone())
                        .data(json!({ "export": export.id, "day": manifest.day,
                                      "count": manifest.count, "object": manifest.object,
                                      "sha256": manifest.sha256, "manifest_sha256": hash })),
                )
                .await?;
                previous = Some(hash);
                written.push(manifest);
            }
            Err(e) => {
                error = Some(format!("{}: {e}", day_text(day)));
                break;
            }
        }
    }
    if let Some(why) = &error {
        sqlx::query(
            "UPDATE p_teams.audit_exports SET last_run_at = now(), last_error = $2 WHERE id = $1",
        )
        .bind(&export.id)
        .bind(why)
        .execute(&mut *tx)
        .await
        .map_err(|e| internal("save", e))?;
        if export.last_error.is_none() {
            notify_failure(tx, export, why).await?;
        }
    }
    Ok(Run { written, error })
}

/// Tells the team's owners and admins that its export failed (on each one's own topic, which the
/// notifications plugin reads).
async fn notify_failure(tx: &mut PgConnection, export: &Locked, why: &str) -> Result<(), OneError> {
    let admins: Vec<String> = sqlx::query_scalar(
        "SELECT account_id FROM one_memberships
          WHERE workspace_id = $1 AND role IN ('owner', 'admin')",
    )
    .bind(export.workspace.to_string())
    .fetch_all(&mut *tx)
    .await
    .map_err(|e| internal("admins", e))?;
    for account in admins {
        OutboxWriter::append(
            tx,
            &PendingEvent::new(
                format!("user:{account}"),
                "audit.export_failed",
                json!({ "workspace_id": export.workspace.to_string(), "export": export.id,
                        "error": why }),
            ),
        )
        .await?;
    }
    Ok(())
}

/// The store exports go to, as the plugin's declared prefixes allow.
fn store(storages: &Storages) -> Result<Arc<dyn Storage>, OneError> {
    storages
        .pick(crate::MANIFEST.storage, None)
        .ok_or_else(|| OneError::invalid("no object storage is configured for audit exports"))
}

/// One pass of the job: every export with a due day, each on its own locked row (a row another
/// worker holds is skipped).
pub(crate) async fn run_due(
    pool: &PgPool,
    places: &Places,
    now: OffsetDateTime,
) -> Result<usize, OneError> {
    let until = due_day(now);
    let ids: Vec<String> = sqlx::query_scalar(
        "SELECT id FROM p_teams.audit_exports
          WHERE last_day IS NULL OR last_day < $1 ORDER BY id",
    )
    .bind(until)
    .fetch_all(pool)
    .await
    .map_err(|e| internal("due", e))?;
    let mut ran = 0;
    for id in ids {
        let mut tx = pool.begin().await.map_err(|e| internal("begin", e))?;
        let row = sqlx::query(
            "SELECT id, workspace_id, destination, secret_sealed, first_day, last_day,
                    last_manifest_sha256, last_error
               FROM p_teams.audit_exports
              WHERE id = $1 AND (last_day IS NULL OR last_day < $2)
                FOR UPDATE SKIP LOCKED",
        )
        .bind(&id)
        .bind(until)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|e| internal("lock", e))?;
        let Some(row) = row else { continue };
        let export = locked(&row)?;
        run_locked(&mut tx, places, &export, until, &Principal::System).await?;
        tx.commit().await.map_err(|e| internal("commit", e))?;
        ran += 1;
    }
    Ok(ran)
}

/// The hourly job.
pub(crate) struct ExportJob {
    pub(crate) pool: PgPool,
    pub(crate) places: Places,
}

#[async_trait]
impl JobHandler for ExportJob {
    fn kind(&self) -> &'static str {
        JOB
    }

    async fn run(&self, _payload: Value) -> JobOutcome {
        match run_due(&self.pool, &self.places, OffsetDateTime::now_utc()).await {
            Ok(_) => JobOutcome::Done,
            Err(e) => JobOutcome::Retry(e.to_string()),
        }
    }
}

// ── verify ───────────────────────────────────────────────────────────────────

/// One day of a verification.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub(crate) struct DayCheck {
    day: String,
    ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    problem: Option<String>,
}

/// A chain's verification.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct Verification {
    ok: bool,
    days: Vec<DayCheck>,
}

/// Checks the chain from `first` to `last`: each manifest is there and names its day, each object
/// matches its manifest's hash, and each manifest names the hash of the day before's (the first
/// day's link is not checked).
pub(crate) async fn verify(
    store: &dyn Storage,
    workspace: WorkspaceId,
    first: Date,
    last: Date,
) -> Result<Verification, OneError> {
    let mut days = Vec::new();
    let mut previous: Option<String> = None;
    let mut day = first;
    while day <= last {
        let problem = match store.get(&manifest_key(workspace, day)).await? {
            None => {
                previous = None;
                Some("the manifest is missing".to_owned())
            }
            Some((bytes, _)) => {
                let hash = sha256_hex(&bytes);
                let problem = check_day(store, workspace, day, &bytes, previous.as_deref()).await?;
                previous = Some(hash);
                problem
            }
        };
        days.push(DayCheck {
            day: day_text(day),
            ok: problem.is_none(),
            problem,
        });
        day += Duration::days(1);
    }
    Ok(Verification {
        ok: days.iter().all(|d| d.ok),
        days,
    })
}

async fn check_day(
    store: &dyn Storage,
    workspace: WorkspaceId,
    day: Date,
    manifest: &[u8],
    previous: Option<&str>,
) -> Result<Option<String>, OneError> {
    let Ok(manifest) = serde_json::from_slice::<Manifest>(manifest) else {
        return Ok(Some("the manifest is not readable".into()));
    };
    if manifest.day != day_text(day) || manifest.workspace != workspace.to_string() {
        return Ok(Some("the manifest names another day or team".into()));
    }
    if let Some(previous) = previous
        && manifest.previous_manifest_sha256.as_deref() != Some(previous)
    {
        return Ok(Some(
            "the manifest does not name the day before's (a day was changed or replaced)".into(),
        ));
    }
    Ok(match store.get(&manifest.object).await? {
        None => Some("the object is missing".into()),
        Some((bytes, _)) if sha256_hex(&bytes) != manifest.sha256 => {
            Some("the object does not match its manifest".into())
        }
        Some(_) => None,
    })
}

// ── API ──────────────────────────────────────────────────────────────────────

/// What creating an export takes.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct NewExport {
    destination: Destination,
}

/// What a manual run takes: the last day to write (default: the last day due).
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RunInput {
    #[serde(default)]
    day: Option<String>,
}

async fn require(deps: &Deps, principal: &Principal, workspace: WorkspaceId) -> ApiResult<()> {
    deps.tenancy
        .authorize(principal, workspace, EXPORT)
        .await
        .map_err(ApiError::from)
}

async fn list_in(deps: &Deps, workspace: WorkspaceId) -> ApiResult<Vec<ExportView>> {
    let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {VIEW_COLUMNS} FROM p_teams.audit_exports WHERE workspace_id = $1 ORDER BY id"
    )))
    .bind(workspace.to_string())
    .fetch_all(&deps.pool)
    .await
    .map_err(pg)?;
    rows.iter().map(|r| view(r).map_err(pg)).collect()
}

async fn create_in(
    deps: &Deps,
    principal: &Principal,
    workspace: WorkspaceId,
    body: &NewExport,
) -> ApiResult<ExportView> {
    let id = format!("aex_{}", ulid::Ulid::new().to_string().to_lowercase());
    let places = Places::of(deps);
    let sealed = match &body.destination {
        Destination::Platform => None,
        Destination::S3(place) => {
            place.check()?;
            let Some(Secret(secret)) = &place.secret_access_key else {
                return Err(ApiError::invalid(
                    "an s3 destination needs its `secret_access_key`",
                ));
            };
            Some(places.seal(workspace, &id, secret)?)
        }
    };
    if !list_in(deps, workspace).await?.is_empty() {
        return Err(conflict_one());
    }
    let store = places.open(workspace, &id, &body.destination, None)?;
    check_writes(store.as_ref(), workspace, &id).await?;
    let creator = principal
        .account()
        .map_or_else(|| "system".to_owned(), |a| a.to_string());
    let destination = serde_json::to_value(&body.destination)
        .map_err(|e| ApiError::from(internal("destination", e)))?;
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    let inserted = sqlx::query(sqlx::AssertSqlSafe(format!(
        "INSERT INTO p_teams.audit_exports (id, workspace_id, destination, secret_sealed, created_by)
         VALUES ($1, $2, $3, $4, $5) ON CONFLICT (workspace_id) DO NOTHING
         RETURNING {VIEW_COLUMNS}"
    )))
    .bind(&id)
    .bind(workspace.to_string())
    .bind(&destination)
    .bind(&sealed)
    .bind(&creator)
    .fetch_optional(&mut *tx)
    .await
    .map_err(pg)?;
    let Some(row) = inserted else {
        return Err(conflict_one());
    };
    let export = view(&row).map_err(pg)?;
    ever_one_audit::record(
        &mut tx,
        &Entry::new(principal, "audit.export_created")
            .in_workspace(workspace)
            .target(id)
            .data(json!({ "destination": destination })),
    )
    .await
    .map_err(db)?;
    tx.commit().await.map_err(pg)?;
    Ok(export)
}

fn conflict_one() -> ApiError {
    ApiError::conflict("this team already has an audit export; delete it to make another")
}

/// What rotating a bucket's keys takes.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct NewKeys {
    access_key_id: String,
    secret_access_key: Secret,
}

/// Replaces an s3 destination's keys, once the new ones can write there.
async fn rotate_in(
    deps: &Deps,
    principal: &Principal,
    workspace: WorkspaceId,
    id: &str,
    keys: NewKeys,
) -> ApiResult<ExportView> {
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    let export = lock_for_run(&mut tx, workspace, id).await?;
    let Destination::S3(mut place) = export.destination else {
        return Err(ApiError::invalid(
            "only an s3 destination has keys to rotate",
        ));
    };
    let NewKeys {
        access_key_id,
        secret_access_key: Secret(secret),
    } = keys;
    place.access_key_id.clone_from(&access_key_id);
    place.secret_access_key = Some(Secret(secret.clone()));
    place.check()?;
    let places = Places::of(deps);
    let destination = Destination::S3(place);
    let store = places.open(workspace, id, &destination, None)?;
    check_writes(store.as_ref(), workspace, id).await?;
    let sealed = places.seal(workspace, id, &secret)?;
    let stored = serde_json::to_value(&destination)
        .map_err(|e| ApiError::from(internal("destination", e)))?;
    let row = sqlx::query(sqlx::AssertSqlSafe(format!(
        "UPDATE p_teams.audit_exports SET destination = $2, secret_sealed = $3, last_error = NULL
          WHERE id = $1 RETURNING {VIEW_COLUMNS}"
    )))
    .bind(id)
    .bind(&stored)
    .bind(&sealed)
    .fetch_one(&mut *tx)
    .await
    .map_err(pg)?;
    let view = view(&row).map_err(pg)?;
    ever_one_audit::record(
        &mut tx,
        &Entry::new(principal, "audit.export_keys_rotated")
            .in_workspace(workspace)
            .target(id.to_owned())
            .data(json!({ "access_key_id": access_key_id })),
    )
    .await
    .map_err(db)?;
    tx.commit().await.map_err(pg)?;
    Ok(view)
}

async fn delete_in(
    deps: &Deps,
    principal: &Principal,
    workspace: WorkspaceId,
    id: &str,
) -> ApiResult<()> {
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    let gone = sqlx::query(
        "DELETE FROM p_teams.audit_exports WHERE id = $1 AND workspace_id = $2 RETURNING id",
    )
    .bind(id)
    .bind(workspace.to_string())
    .fetch_optional(&mut *tx)
    .await
    .map_err(pg)?;
    if gone.is_none() {
        return Err(ApiError::not_found("audit export"));
    }
    ever_one_audit::record(
        &mut tx,
        &Entry::new(principal, "audit.export_deleted")
            .in_workspace(workspace)
            .target(id.to_owned()),
    )
    .await
    .map_err(db)?;
    tx.commit().await.map_err(pg)?;
    Ok(())
}

/// Locks the team's export `id` for a run, or answers why not.
async fn lock_for_run(
    tx: &mut PgConnection,
    workspace: WorkspaceId,
    id: &str,
) -> ApiResult<Locked> {
    let row = sqlx::query(
        "SELECT id, workspace_id, destination, secret_sealed, first_day, last_day,
                    last_manifest_sha256, last_error
           FROM p_teams.audit_exports WHERE id = $1 AND workspace_id = $2
            FOR UPDATE NOWAIT",
    )
    .bind(id)
    .bind(workspace.to_string())
    .fetch_optional(&mut *tx)
    .await;
    match row {
        Ok(Some(row)) => locked(&row).map_err(ApiError::from),
        Ok(None) => Err(ApiError::not_found("audit export")),
        // 55P03: lock_not_available.
        Err(sqlx::Error::Database(e)) if e.code().as_deref() == Some("55P03") => Err(
            ApiError::conflict("this export is running; try again when it is done"),
        ),
        Err(e) => Err(pg(e)),
    }
}

async fn run_in(
    deps: &Deps,
    principal: &Principal,
    workspace: WorkspaceId,
    id: &str,
    input: &RunInput,
) -> ApiResult<Run> {
    let due = due_day(OffsetDateTime::now_utc());
    let until = match input.day.as_deref() {
        Some(text) => day_of("day", text)?,
        None => due,
    };
    let today = OffsetDateTime::now_utc().date();
    if until >= today {
        return Err(ApiError::invalid("`day` is a day that has ended (UTC)"));
    }
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    let export = lock_for_run(&mut tx, workspace, id).await?;
    if export.last_day.is_some_and(|last| until <= last) {
        return Err(ApiError::conflict(format!(
            "{} is already exported; days are written once",
            day_text(until)
        )));
    }
    let run = run_locked(&mut tx, &Places::of(deps), &export, until, principal).await?;
    tx.commit().await.map_err(pg)?;
    Ok(run)
}

async fn verify_in(deps: &Deps, workspace: WorkspaceId, id: &str) -> ApiResult<Verification> {
    let row = sqlx::query(
        "SELECT destination, secret_sealed, first_day, last_day
           FROM p_teams.audit_exports WHERE id = $1 AND workspace_id = $2",
    )
    .bind(id)
    .bind(workspace.to_string())
    .fetch_optional(&deps.pool)
    .await
    .map_err(pg)?
    .ok_or_else(|| ApiError::not_found("audit export"))?;
    let first: Option<Date> = row.try_get("first_day").map_err(pg)?;
    let last: Option<Date> = row.try_get("last_day").map_err(pg)?;
    let (Some(first), Some(last)) = (first, last) else {
        return Ok(Verification {
            ok: true,
            days: Vec::new(),
        });
    };
    let destination: Value = row.try_get("destination").map_err(pg)?;
    let destination: Destination =
        serde_json::from_value(destination).map_err(|e| internal("destination", e))?;
    let sealed: Option<String> = row.try_get("secret_sealed").map_err(pg)?;
    let store = Places::of(deps).open(workspace, id, &destination, sealed.as_deref())?;
    Ok(verify(store.as_ref(), workspace, first, last).await?)
}

/// `GET /v1/teams/{team}/audit/exports`.
pub(crate) async fn list(
    State(deps): State<Deps>,
    CurrentPrincipal(principal): CurrentPrincipal,
    Path(team): Path<String>,
) -> ApiResult<Json<Vec<ExportView>>> {
    let workspace = team_id(&deps, &principal, &team).await?;
    require(&deps, &principal, workspace).await?;
    Ok(Json(list_in(&deps, workspace).await?))
}

/// `POST /v1/teams/{team}/audit/exports`.
pub(crate) async fn create(
    State(deps): State<Deps>,
    CurrentPrincipal(principal): CurrentPrincipal,
    Path(team): Path<String>,
    Json(body): Json<NewExport>,
) -> ApiResult<(StatusCode, Json<ExportView>)> {
    let workspace = team_id(&deps, &principal, &team).await?;
    require(&deps, &principal, workspace).await?;
    let export = create_in(&deps, &principal, workspace, &body).await?;
    Ok((StatusCode::CREATED, Json(export)))
}

/// `DELETE /v1/teams/{team}/audit/exports/{id}`: the schedule goes; the files stay.
pub(crate) async fn remove(
    State(deps): State<Deps>,
    CurrentPrincipal(principal): CurrentPrincipal,
    Path((team, id)): Path<(String, String)>,
) -> ApiResult<StatusCode> {
    let workspace = team_id(&deps, &principal, &team).await?;
    require(&deps, &principal, workspace).await?;
    delete_in(&deps, &principal, workspace, &id).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// `PATCH /v1/teams/{team}/audit/exports/{id}`: new keys for an s3 destination.
pub(crate) async fn rotate(
    State(deps): State<Deps>,
    CurrentPrincipal(principal): CurrentPrincipal,
    Path((team, id)): Path<(String, String)>,
    Json(keys): Json<NewKeys>,
) -> ApiResult<Json<ExportView>> {
    let workspace = team_id(&deps, &principal, &team).await?;
    require(&deps, &principal, workspace).await?;
    Ok(Json(
        rotate_in(&deps, &principal, workspace, &id, keys).await?,
    ))
}

/// `POST /v1/teams/{team}/audit/exports/{id}:run`.
pub(crate) async fn run(
    State(deps): State<Deps>,
    CurrentPrincipal(principal): CurrentPrincipal,
    Path((team, id_op)): Path<(String, String)>,
    body: axum::body::Bytes,
) -> ApiResult<Json<Run>> {
    let Some(id) = id_op.strip_suffix(":run") else {
        return Err(ApiError::not_found("no such route"));
    };
    let workspace = team_id(&deps, &principal, &team).await?;
    require(&deps, &principal, workspace).await?;
    let input: RunInput = if body.is_empty() {
        RunInput::default()
    } else {
        serde_json::from_slice(&body).map_err(|e| ApiError::invalid(e.to_string()))?
    };
    Ok(Json(
        run_in(&deps, &principal, workspace, id, &input).await?,
    ))
}

/// `GET /v1/teams/{team}/audit/exports/{id}:verify`.
pub(crate) async fn verify_route(
    State(deps): State<Deps>,
    CurrentPrincipal(principal): CurrentPrincipal,
    Path((team, id_op)): Path<(String, String)>,
) -> ApiResult<Json<Verification>> {
    let Some(id) = id_op.strip_suffix(":verify") else {
        return Err(ApiError::not_found("no such route"));
    };
    let workspace = team_id(&deps, &principal, &team).await?;
    require(&deps, &principal, workspace).await?;
    Ok(Json(verify_in(&deps, workspace, id).await?))
}

// ── actions ──────────────────────────────────────────────────────────────────

/// What an action does.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Op {
    List,
    Create,
    Rotate,
    Delete,
    Run,
    Verify,
}

/// `audit.exports.list|create|rotate|delete|run|verify`.
pub(crate) struct ExportsAction(pub(crate) Deps, pub(crate) Op);

fn id_of(input: &Value) -> Result<String, OneError> {
    input["id"]
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| OneError::invalid("`id` names the export"))
}

#[async_trait]
impl Action for ExportsAction {
    fn name(&self) -> &'static str {
        match self.1 {
            Op::List => "audit.exports.list",
            Op::Create => "audit.exports.create",
            Op::Rotate => "audit.exports.rotate",
            Op::Delete => "audit.exports.delete",
            Op::Run => "audit.exports.run",
            Op::Verify => "audit.exports.verify",
        }
    }
    fn description(&self) -> &'static str {
        match self.1 {
            Op::List => "List the team's scheduled audit export, with its last day and last error.",
            Op::Create => {
                "Schedule the team's daily audit export (JSON lines, compressed, with a chained manifest a day) to the installation's object store or the team's own S3-compatible bucket."
            }
            Op::Rotate => {
                "Replace the keys of the audit export's S3-compatible bucket; the new ones must be able to write there."
            }
            Op::Delete => {
                "Stop the team's scheduled audit export. The files written stay where they are."
            }
            Op::Run => {
                "Write the scheduled audit export's due days now, up to `day` (a day that has ended, UTC)."
            }
            Op::Verify => {
                "Check the scheduled audit export's manifest chain: every day's object and its link to the day before."
            }
        }
    }
    fn input_schema(&self) -> Value {
        let id = json!({ "type": "string", "maxLength": 64 });
        match self.1 {
            Op::List => json!({ "type": "object", "additionalProperties": false }),
            Op::Create => json!({
                "type": "object",
                "properties": { "destination": {
                    "type": "object",
                    "properties": {
                        "kind": { "type": "string", "enum": ["platform", "s3"] },
                        "endpoint": { "type": "string", "maxLength": 2048,
                                      "description": "An s3 destination's https endpoint." },
                        "region": { "type": "string", "maxLength": 64 },
                        "bucket": { "type": "string", "maxLength": 63 },
                        "prefix": { "type": "string", "maxLength": 256 },
                        "path_style": { "type": "boolean" },
                        "access_key_id": { "type": "string", "maxLength": 256,
                                           "writeOnly": true },
                        "secret_access_key": { "type": "string", "maxLength": 1024,
                                               "writeOnly": true,
                                               "description": "Sealed; never shown again." } },
                    "required": ["kind"], "additionalProperties": false } },
                "required": ["destination"], "additionalProperties": false
            }),
            Op::Rotate => json!({
                "type": "object",
                "properties": { "id": id,
                                "access_key_id": { "type": "string", "maxLength": 256,
                                                   "writeOnly": true },
                                "secret_access_key": { "type": "string", "maxLength": 1024,
                                                       "writeOnly": true } },
                "required": ["id", "access_key_id", "secret_access_key"],
                "additionalProperties": false
            }),
            Op::Delete | Op::Verify => json!({
                "type": "object", "properties": { "id": id },
                "required": ["id"], "additionalProperties": false
            }),
            Op::Run => json!({
                "type": "object",
                "properties": { "id": id,
                                "day": { "type": "string", "maxLength": 10,
                                         "description": "The last day to write, YYYY-MM-DD (UTC)." } },
                "required": ["id"], "additionalProperties": false
            }),
        }
    }
    fn permission(&self) -> &'static str {
        EXPORT
    }
    fn destructive(&self) -> bool {
        matches!(self.1, Op::Delete)
    }
    fn read_only(&self) -> bool {
        matches!(self.1, Op::List | Op::Verify)
    }
    async fn run(&self, cx: &ActionContext, input: Value) -> Result<Value, OneError> {
        let deps = &self.0;
        let (principal, workspace) = (&cx.principal, cx.workspace);
        let answer = match self.1 {
            Op::List => list_in(deps, workspace)
                .await
                .map(|v| json!({ "exports": v })),
            Op::Create => {
                let body: NewExport =
                    serde_json::from_value(input).map_err(|e| OneError::invalid(e.to_string()))?;
                create_in(deps, principal, workspace, &body)
                    .await
                    .map(|v| json!(v))
            }
            Op::Rotate => {
                let id = id_of(&input)?;
                let mut keys = input;
                if let Some(map) = keys.as_object_mut() {
                    map.remove("id");
                }
                let keys: NewKeys =
                    serde_json::from_value(keys).map_err(|e| OneError::invalid(e.to_string()))?;
                rotate_in(deps, principal, workspace, &id, keys)
                    .await
                    .map(|v| json!(v))
            }
            Op::Delete => delete_in(deps, principal, workspace, &id_of(&input)?)
                .await
                .map(|()| json!({ "deleted": true })),
            Op::Run => {
                let id = id_of(&input)?;
                let day = input["day"].as_str().map(str::to_owned);
                run_in(deps, principal, workspace, &id, &RunInput { day })
                    .await
                    .map(|v| json!(v))
            }
            Op::Verify => verify_in(deps, workspace, &id_of(&input)?)
                .await
                .map(|v| json!(v)),
        };
        answer.map_err(crate::actions::api_to_one)
    }
}

/// The export's actions.
pub(crate) fn actions(deps: &Deps) -> Vec<Arc<dyn Action>> {
    [
        Op::List,
        Op::Create,
        Op::Rotate,
        Op::Delete,
        Op::Run,
        Op::Verify,
    ]
    .into_iter()
    .map(|op| Arc::new(ExportsAction(deps.clone(), op)) as Arc<dyn Action>)
    .collect()
}

#[cfg(test)]
mod tests {
    use time::macros::{date, datetime};

    use super::{
        Destination, SECRET_COLUMN, WorkspaceId, days_to_write, due_day, manifest_key, object_key,
        secret_aad,
    };

    #[test]
    fn the_due_day_is_yesterday_from_two_in_the_morning() {
        assert_eq!(
            due_day(datetime!(2026-11-22 01:59 UTC)),
            date!(2026 - 11 - 20)
        );
        assert_eq!(
            due_day(datetime!(2026-11-22 02:00 UTC)),
            date!(2026 - 11 - 21)
        );
        assert_eq!(
            due_day(datetime!(2026-11-22 23:00 +02:00)),
            date!(2026 - 11 - 21)
        );
    }

    #[test]
    fn a_run_writes_from_the_day_after_the_last_a_week_at_most() {
        let until = date!(2026 - 11 - 21);
        assert_eq!(
            days_to_write(None, until),
            [until],
            "the first run writes one day"
        );
        assert_eq!(
            days_to_write(Some(date!(2026 - 11 - 19)), until),
            [date!(2026 - 11 - 20), until]
        );
        assert_eq!(days_to_write(Some(until), until), Vec::<time::Date>::new());
        let behind = days_to_write(Some(date!(2026 - 11 - 1)), until);
        assert_eq!(behind.len(), 7);
        assert_eq!(behind[0], date!(2026 - 11 - 2));
    }

    #[test]
    fn keys_are_lowercase_under_the_team() {
        let ws = "01JABCDEFGHJKMNPQRSTVWXYZ0".parse().unwrap();
        let day = date!(2026 - 11 - 21);
        assert_eq!(
            object_key(ws, day),
            "audit/01jabcdefghjkmnpqrstvwxyz0/2026-11-21.jsonl.zst"
        );
        assert!(ever_one_storage_api::valid_key(&manifest_key(ws, day)));
    }

    #[test]
    fn the_declared_sealed_column_names_the_aad_the_secret_is_sealed_under() {
        let ws: WorkspaceId = "01JABCDEFGHJKMNPQRSTVWXYZ0".parse().unwrap();
        let row = |column: &str| match column {
            "workspace_id" => Some(ws.to_string()),
            "id" => Some("01JEXPORT".to_owned()),
            _ => None,
        };
        assert_eq!(
            SECRET_COLUMN.aad_for(row).as_deref(),
            Some(secret_aad(ws, "01JEXPORT").as_str())
        );
    }

    #[test]
    fn a_destination_is_the_platform_or_a_bucket_whose_secret_never_leaves() {
        let d: Destination =
            serde_json::from_value(serde_json::json!({ "kind": "platform" })).unwrap();
        assert_eq!(d, Destination::Platform);
        let bucket = serde_json::json!({
            "kind": "s3", "endpoint": "https://s3.eu-central-1.amazonaws.com",
            "region": "eu-central-1", "bucket": "team-audit", "prefix": "one/",
            "access_key_id": "AKIAEXAMPLE", "secret_access_key": "never-shown"
        });
        let d: Destination = serde_json::from_value(bucket.clone()).unwrap();
        let Destination::S3(place) = &d else {
            panic!("an s3 destination: {d:?}")
        };
        assert!(place.check().is_ok());
        let stored = serde_json::to_value(&d).unwrap();
        assert_eq!(stored["kind"], "s3");
        assert_eq!(stored["access_key_id"], "AKIAEXAMPLE");
        assert!(stored.get("secret_access_key").is_none(), "{stored}");
        assert!(!format!("{d:?}").contains("never-shown"));
        let back: Destination = serde_json::from_value(stored).unwrap();
        let Destination::S3(back) = back else {
            panic!("an s3 destination")
        };
        assert!(back.secret_access_key.is_none());
        for (field, value) in [
            ("endpoint", serde_json::json!("")),
            ("bucket", serde_json::json!("x".repeat(64))),
            ("prefix", serde_json::json!("no-slash")),
            ("prefix", serde_json::json!("Upper/")),
        ] {
            let mut wrong = bucket.clone();
            wrong[field] = value;
            let Destination::S3(place) = serde_json::from_value(wrong).unwrap() else {
                panic!("an s3 destination")
            };
            assert!(place.check().is_err(), "{field}");
        }
        let mut unknown = bucket;
        unknown["acl"] = serde_json::json!("public-read");
        assert!(serde_json::from_value::<Destination>(unknown).is_err());
        assert!(
            serde_json::from_value::<Destination>(serde_json::json!({ "kind": "gcs" })).is_err()
        );
    }
}
