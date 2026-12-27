//! `backups.run` (decision 13): one backup of a database, as an H02 program.
//!
//! `admit` (the destination is not failing; the catalogue row) → `upload` (the destination's
//! multipart upload) → `dump` (presigned part URLs and the source's plan, its password resolved
//! now, on the standard input of an H19 system run of the database's process image with the
//! helper mounted) → `wait` (the run's status) → `complete` (One completes the upload from the
//! parts the store holds; its size is the helper's) → `verify` (One streams the object through
//! `verify_in` with the key's identity: `verified`). A failure aborts the upload (`abort`).
//!
//! Nothing secret is kept in the program's state: part URLs and the password are made in the
//! step that hands them to the run, and the run's output is redacted with the password before it
//! is stored.

use std::io::Read;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use ever_one_backup_api::{
    BackupDestination, BackupDestinations, BackupSources, DumpSource, UploadPlan, object_key,
};
use ever_one_core::{OneError, WorkspaceId};
use ever_one_crypto::Sealer;
use ever_one_deploy_api::workload_target::{
    IdempotencyKey, RunRequest, RunState, Subject, TargetCx, TargetDirectory, WorkloadTargets,
};
use ever_one_plugin_api::{Action, ActionContext};
use ever_one_programs::{
    Flow, OnConflict, Program, Spec, StartOptions, Starter, StepCx, StepError, StepResult,
};
use futures_util::StreamExt as _;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::PgPool;

/// The program's kind.
pub(crate) const KIND: &str = "backups.run";

/// Where the agent mounts its tools in a system run (node-proto `HELPER_BIN_TARGET`).
const HELPER: &str = "/ever/bin/ever-backup-helper";

/// A part's size when the subject has no backup yet (decision 11: at least 16 MiB).
const FIRST_PART: u64 = 16 * 1024 * 1024;

/// Part URLs a run is given at the least, and at the most.
const URLS: (u64, u64) = (4, 1000);

/// How long a dump may run (decision 13's default timeout: 6 h).
const DUMP_DEADLINE_S: u32 = 6 * 3600;

/// A backup's archive roots, `meta` required.
const ROOTS: [&str; 3] = ["meta", "dump", "volume"];

/// What the program remembers (never a URL or a password).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct State {
    pub(crate) backup: String,
    pub(crate) workspace: Option<WorkspaceId>,
    pub(crate) subject_kind: String,
    pub(crate) subject: String,
    pub(crate) destination: String,
    pub(crate) key: String,
    #[serde(default)]
    pub(crate) object_key: Option<String>,
    #[serde(default)]
    pub(crate) upload_id: Option<String>,
    #[serde(default)]
    pub(crate) part_size: u64,
    #[serde(default)]
    pub(crate) urls: u32,
    #[serde(default)]
    pub(crate) target: Option<String>,
    #[serde(default)]
    pub(crate) run: Option<RunAt>,
    #[serde(default)]
    pub(crate) figures: Option<Value>,
}

/// Where the dump runs: what `run_status` needs again.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct RunAt {
    pub(crate) project: String,
    pub(crate) environment: String,
    pub(crate) resource: String,
    pub(crate) key: String,
    pub(crate) target_ref: Option<String>,
}

/// What a run needs from the plugin.
#[derive(Clone)]
pub(crate) struct Runs {
    pub(crate) pool: PgPool,
    pub(crate) sealer: Option<Arc<Sealer>>,
    pub(crate) registry: BackupDestinations,
    pub(crate) sources: BackupSources,
    pub(crate) targets: WorkloadTargets,
    pub(crate) directory: TargetDirectory,
}

/// The program.
pub(crate) struct BackupRun(pub(crate) Runs);

fn transient(e: impl std::fmt::Display) -> StepError {
    StepError::transient(e.to_string())
}

/// The helper's figures (its one JSON line on standard output).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub(crate) struct Figures {
    pub(crate) format: String,
    pub(crate) file_count: u64,
    pub(crate) bytes_plain: u64,
    pub(crate) sha256_tar: String,
    pub(crate) parts: u32,
    pub(crate) bytes_cipher: u64,
    pub(crate) sha256_cipher: String,
}

/// The figures in a run's output: its last line that reads as them.
#[must_use]
pub(crate) fn figures(tail: &str) -> Option<Figures> {
    tail.lines()
        .rev()
        .find_map(|line| serde_json::from_str::<Figures>(line.trim()).ok())
}

/// A part size and a number of part URLs for a subject whose last object was `last` bytes: parts
/// of at least [`FIRST_PART`], and URLs enough for twice its size.
#[must_use]
pub(crate) fn sizing(last: Option<u64>) -> (u64, u32) {
    let Some(last) = last.filter(|l| *l > 0) else {
        return (FIRST_PART, u32::try_from(URLS.0 * 16).unwrap_or(64));
    };
    let want = last.saturating_mul(2);
    let part = FIRST_PART.max(want.div_ceil(URLS.1));
    let urls = want.div_ceil(part).clamp(URLS.0, URLS.1);
    (part, u32::try_from(urls).unwrap_or(1000))
}

/// The standard input the helper reads: the password line, then the plan.
#[must_use]
pub(crate) fn stdin(
    source: &DumpSource,
    recipients: &[String],
    part_size: u64,
    urls: &[(u32, String)],
    meta: &Value,
) -> String {
    let plan = json!({
        "engine": source.engine,
        "host": source.host,
        "port": source.port,
        "user": source.user,
        "databases": source.databases,
        "globals": true,
        "recipients": recipients,
        "part_size": part_size,
        "parts": urls.iter().map(|(n, u)| json!({ "number": n, "url": u })).collect::<Vec<_>>(),
        "meta": meta,
    });
    format!("password {}\n{plan}", source.password.expose())
}

impl BackupRun {
    async fn destination(&self, state: &State) -> Result<Arc<dyn BackupDestination>, StepError> {
        let workspace = state.workspace.map(|w| w.to_string());
        crate::destinations::open(
            &self.0.pool,
            self.0.sealer.as_deref(),
            &self.0.registry,
            workspace.as_deref(),
            &state.destination,
        )
        .await
        .map_err(|e| StepError::permanent(e.to_string()))
    }

    async fn plan(&self, state: &State) -> Result<DumpSource, StepError> {
        let source = self.0.sources.get(&state.subject_kind).ok_or_else(|| {
            StepError::permanent(format!("no `{}` source here", state.subject_kind))
        })?;
        source
            .plan(state.workspace, &state.subject)
            .await
            .map_err(|e| match e {
                OneError::NotFound(_) | OneError::Invalid(_) => StepError::permanent(e.to_string()),
                e => transient(e),
            })
    }

    async fn record(&self, backup: &str, set: &str, values: Vec<Value>) -> Result<(), StepError> {
        let mut q = sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE p_backups.backups SET {set} WHERE id = $1"
        )))
        .bind(backup);
        for v in values {
            q = q.bind(v);
        }
        q.execute(&self.0.pool).await.map_err(transient)?;
        Ok(())
    }

    async fn admit(&self, state: &mut State) -> StepResult {
        let health: Option<String> = sqlx::query_scalar(
            "SELECT health FROM p_backups.destinations WHERE id = $1 AND deleted_at IS NULL",
        )
        .bind(&state.destination)
        .fetch_optional(&self.0.pool)
        .await
        .map_err(transient)?;
        match health.as_deref() {
            None => return Ok(Flow::fail("the destination is gone")),
            Some("failing") => {
                return Ok(Flow::fail(
                    "the destination is failing its check; a run waits for it to pass",
                ));
            }
            Some(_) => {}
        }
        let last: Option<i64> = sqlx::query_scalar(
            "SELECT bytes_cipher FROM p_backups.backups
              WHERE subject_id = $1 AND status IN ('verified', 'restore-verified')
              ORDER BY started_at DESC LIMIT 1",
        )
        .bind(&state.subject)
        .fetch_optional(&self.0.pool)
        .await
        .map_err(transient)?
        .flatten();
        let (part_size, urls) = sizing(last.and_then(|l| u64::try_from(l).ok()));
        let now = time::OffsetDateTime::now_utc();
        let workspace = state
            .workspace
            .map_or_else(|| "instance".to_owned(), |w| w.to_string());
        let key = object_key(
            &workspace,
            &state.subject,
            now.year(),
            u8::from(now.month()),
            &state.backup,
        )
        .map_err(|e| StepError::permanent(e.to_string()))?;
        state.object_key = Some(key);
        state.part_size = part_size;
        state.urls = urls;
        Ok(Flow::next("upload"))
    }

    async fn upload(&self, state: &mut State) -> StepResult {
        let destination = self.destination(state).await?;
        let key = state.object_key.clone().unwrap_or_default();
        let plan = destination
            .begin_upload(&key, state.part_size)
            .await
            .map_err(|e| {
                if e.may_pass() {
                    transient(e)
                } else {
                    StepError::permanent(e.to_string())
                }
            })?;
        if !matches!(plan, UploadPlan::PartUrls { .. }) {
            let _ = destination.abort_upload(&key, plan.upload_id()).await;
            return Ok(Flow::fail(
                "the destination takes no upload from a node (a bucket does): choose an S3 destination",
            ));
        }
        state.upload_id = Some(plan.upload_id().to_owned());
        self.record(&state.backup, "object_key = $2#>>'{}'", vec![json!(key)])
            .await?;
        Ok(Flow::next("dump"))
    }

    async fn dump(&self, state: &mut State) -> StepResult {
        let source = self.plan(state).await?;
        if !ever_one_op_secrets::password_shaped(source.password.expose()) {
            return Ok(Flow::fail(
                "op_secret_shape: the database's admin password is not a password's shape (40 letters and digits)",
            ));
        }
        let destination = self.destination(state).await?;
        let key = state.object_key.clone().unwrap_or_default();
        let upload = state.upload_id.clone().unwrap_or_default();
        let mut urls = Vec::new();
        let mut first = 1_u32;
        while first <= state.urls {
            let count = (state.urls - first + 1).min(1000);
            for url in destination
                .part_urls(&key, &upload, first, count)
                .await
                .map_err(transient)?
            {
                urls.push((url.number, url.url));
            }
            first += count;
        }
        let recipients: Vec<String> =
            sqlx::query_scalar("SELECT unnest(recipients) FROM p_backups.keys WHERE id = $1")
                .bind(&state.key)
                .fetch_all(&self.0.pool)
                .await
                .map_err(transient)?;
        let meta = json!({
            "backup_id": state.backup,
            "source": { "kind": state.subject_kind, "id": state.subject,
                        "engine": source.engine, "version": source.version },
            "method": "dump",
            "databases": source.databases,
        });
        let input = stdin(&source, &recipients, state.part_size, &urls, &meta);
        let row = self
            .0
            .directory
            .resolve(&source.target)
            .await
            .map_err(transient)?
            .ok_or_else(|| {
                StepError::permanent(format!("the target `{}` is gone", source.target))
            })?;
        let adapter = self.0.targets.get(row.kind).ok_or_else(|| {
            StepError::permanent(format!("no adapter runs `{:?}` targets here", row.kind))
        })?;
        let subject = Subject::new(
            row_workspace(state.workspace, &source)?,
            source.project.clone(),
            source.environment.clone(),
            source.resource.clone(),
        );
        let run_key = format!("backup-{}", state.backup);
        let request = RunRequest::new(vec![HELPER.to_owned(), "dump".to_owned()])
            .in_process(source.process.clone())
            .system()
            .with_helper_bin()
            .with_stdin(input)
            .with_deadline(DUMP_DEADLINE_S);
        let handle = adapter
            .run(
                &TargetCx::default(),
                &row,
                &subject,
                request,
                IdempotencyKey::new(run_key.clone())
                    .ok_or_else(|| StepError::permanent("a run key"))?,
            )
            .await
            .map_err(|e| {
                transient(ever_one_op_secrets::kept(
                    &e.to_string(),
                    false,
                    &[source.password.expose()],
                ))
            })?;
        state.target = Some(source.target.clone());
        state.run = Some(RunAt {
            project: source.project,
            environment: source.environment,
            resource: source.resource,
            key: run_key,
            target_ref: handle.target_ref,
        });
        Ok(Flow::next("wait"))
    }

    async fn wait(&self, state: &mut State) -> StepResult {
        let (Some(target), Some(at)) = (state.target.clone(), state.run.clone()) else {
            return Ok(Flow::next("dump"));
        };
        let row = self
            .0
            .directory
            .resolve(&target)
            .await
            .map_err(transient)?
            .ok_or_else(|| StepError::permanent(format!("the target `{target}` is gone")))?;
        let adapter = self
            .0
            .targets
            .get(row.kind)
            .ok_or_else(|| StepError::permanent("no adapter for the run's target"))?;
        let workspace = state
            .workspace
            .ok_or_else(|| StepError::permanent("a dump run belongs to a workspace"))?;
        let subject = Subject::new(workspace, at.project, at.environment, at.resource);
        let handle = ever_one_deploy_api::workload_target::RunHandle {
            run_key: at.key,
            target_ref: at.target_ref,
        };
        let status = adapter
            .run_status(&TargetCx::default(), &row, &subject, &handle)
            .await
            .map_err(transient)?;
        match status.state {
            RunState::Succeeded => {
                let found = status.tail.as_deref().and_then(figures);
                let Some(found) = found else {
                    return Ok(Flow::fail("the dump ended without its figures"));
                };
                state.figures = Some(serde_json::to_value(&found).map_err(transient)?);
                Ok(Flow::next("complete"))
            }
            RunState::Failed | RunState::Canceled | RunState::TimedOut => {
                // Redacted with the password the run was given, resolved again.
                let password = self.plan(state).await.map(|s| s.password);
                let values: Vec<&str> = match &password {
                    Ok(p) => vec![p.expose()],
                    Err(_) => Vec::new(),
                };
                let tail = status.tail.unwrap_or_default();
                let why = ever_one_op_secrets::kept(&tail, false, &values);
                self.record(
                    &state.backup,
                    "error = $2#>>'{}'",
                    vec![json!(format!("the dump failed: {why}"))],
                )
                .await?;
                Ok(Flow::fail(format!("the dump failed: {why}")))
            }
            _ => Ok(Flow::sleep(
                time::OffsetDateTime::now_utc(),
                Duration::from_secs(5),
            )),
        }
    }

    async fn complete(&self, state: &mut State) -> StepResult {
        let figures: Figures = serde_json::from_value(state.figures.clone().unwrap_or_default())
            .map_err(|e| StepError::permanent(e.to_string()))?;
        let destination = self.destination(state).await?;
        let key = state.object_key.clone().unwrap_or_default();
        let size = destination
            .complete_upload(&key, &state.upload_id.clone().unwrap_or_default())
            .await
            .map_err(transient)?;
        if size != figures.bytes_cipher {
            return Ok(Flow::fail(format!(
                "the object holds {size} bytes; the dump wrote {}",
                figures.bytes_cipher
            )));
        }
        self.record(
            &state.backup,
            "status = 'uploaded', bytes_plain = ($2#>>'{}')::bigint, bytes_cipher = ($3#>>'{}')::bigint,
             file_count = ($4#>>'{}')::bigint, sha256_tar = $5#>>'{}', sha256_cipher = $6#>>'{}',
             finished_at = now()",
            vec![
                json!(figures.bytes_plain),
                json!(figures.bytes_cipher),
                json!(figures.file_count),
                json!(figures.sha256_tar),
                json!(figures.sha256_cipher),
            ],
        )
        .await?;
        Ok(Flow::next("verify"))
    }

    async fn verify(&self, state: &mut State) -> StepResult {
        let figures: Figures = serde_json::from_value(state.figures.clone().unwrap_or_default())
            .map_err(|e| StepError::permanent(e.to_string()))?;
        let destination = self.destination(state).await?;
        let key = state.object_key.clone().unwrap_or_default();
        let identity = crate::keys::identity(&self.0.pool, self.0.sealer.as_deref(), &state.key)
            .await
            .map_err(transient)?;
        let mut stream = destination.get_range(&key, None).await.map_err(transient)?;
        let (tx, rx) = std::sync::mpsc::sync_channel::<Bytes>(4);
        let manifest = ever_one_workspace_export::Manifest {
            file_count: figures.file_count,
            bytes: figures.bytes_plain,
            sha256_tar: figures.sha256_tar.clone(),
            sha256_ciphertext: figures.sha256_cipher.clone(),
            git_heads: std::collections::BTreeMap::new(),
            skipped: 0,
            format: figures.format.clone(),
        };
        let checked = tokio::task::spawn_blocking(move || match identity {
            Some(identity) => ever_one_workspace_export::verify_in(
                ChannelReader::new(rx),
                &identity,
                &manifest,
                &ROOTS,
            )
            .map(|_| ())
            .map_err(|e| e.to_string()),
            // A `customer` key: One cannot decrypt; the ciphertext's hash is checked.
            None => ciphertext_only(ChannelReader::new(rx), &manifest.sha256_ciphertext),
        });
        let mut fed = Ok(());
        while let Some(chunk) = stream.next().await {
            match chunk {
                Ok(bytes) => {
                    if tx.send(bytes).is_err() {
                        break;
                    }
                }
                Err(e) => {
                    fed = Err(e.to_string());
                    break;
                }
            }
        }
        drop(tx);
        let checked = checked.await.map_err(transient)?;
        if let Err(e) = fed {
            return Err(transient(e));
        }
        if let Err(e) = checked {
            self.record(
                &state.backup,
                "status = 'failed', error = $2#>>'{}'",
                vec![json!(format!("verification: {e}"))],
            )
            .await?;
            return Ok(Flow::fail(format!("verification: {e}")));
        }
        self.record(
            &state.backup,
            "status = 'verified', verified_at = now()",
            Vec::new(),
        )
        .await?;
        Flow::done(&json!({ "backup": state.backup, "status": "verified" }))
    }

    async fn abort(&self, state: &mut State) -> StepResult {
        if let (Some(key), Some(upload)) = (&state.object_key, &state.upload_id)
            && let Ok(destination) = self.destination(state).await
        {
            let _ = destination.abort_upload(key, upload).await;
        }
        self.record(
            &state.backup,
            "status = CASE WHEN status IN ('verified', 'restore-verified') THEN status ELSE 'failed' END,
             finished_at = coalesce(finished_at, now())",
            Vec::new(),
        )
        .await?;
        Flow::done(&json!({ "backup": state.backup, "status": "failed" }))
    }
}

fn row_workspace(
    workspace: Option<WorkspaceId>,
    _source: &DumpSource,
) -> Result<WorkspaceId, StepError> {
    workspace.ok_or_else(|| StepError::permanent("a dump run belongs to a workspace"))
}

/// The ciphertext's SHA-256 against the figures' (a `customer` key's backup).
fn ciphertext_only(mut input: impl Read, expected: &str) -> Result<(), String> {
    use sha2::Digest as _;
    let mut hash = sha2::Sha256::new();
    let mut buf = vec![0_u8; 64 * 1024];
    loop {
        let n = input.read(&mut buf).map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        hash.update(&buf[..n]);
    }
    let got = hex::encode(hash.finalize());
    if got == expected {
        Ok(())
    } else {
        Err(format!("sha256_cipher: {got}, the dump wrote {expected}"))
    }
}

/// A `Read` over chunks a task sends.
struct ChannelReader {
    rx: std::sync::mpsc::Receiver<Bytes>,
    current: Bytes,
}

impl ChannelReader {
    const fn new(rx: std::sync::mpsc::Receiver<Bytes>) -> Self {
        Self {
            rx,
            current: Bytes::new(),
        }
    }
}

impl Read for ChannelReader {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        while self.current.is_empty() {
            match self.rx.recv() {
                Ok(next) => self.current = next,
                Err(_) => return Ok(0),
            }
        }
        let n = buf.len().min(self.current.len());
        buf[..n].copy_from_slice(&self.current[..n]);
        self.current = self.current.slice(n..);
        Ok(n)
    }
}

#[async_trait]
impl Program for BackupRun {
    const KIND: &'static str = KIND;
    type State = State;

    fn spec(&self) -> Spec {
        Spec {
            start: "admit",
            group: Some("backups"),
            on_fail: Some("abort"),
            max_attempts: 20,
            hard_deadline: Some(Duration::from_hours(8)),
            ..Spec::DEFAULT
        }
    }

    async fn step(&self, cx: &mut StepCx<'_>, state: &mut State) -> StepResult {
        match cx.label() {
            "admit" => self.admit(state).await,
            "upload" => self.upload(state).await,
            "dump" => self.dump(state).await,
            "wait" => self.wait(state).await,
            "complete" => self.complete(state).await,
            "verify" => self.verify(state).await,
            "abort" => self.abort(state).await,
            other => Err(StepError::permanent(format!("no step `{other}`"))),
        }
    }
}

/// `backups.run-now`: a backup of one database now (`manual`), or before a change (`pre-change`,
/// decision 22: the gate's caller then waits for `verified`).
pub(crate) struct RunNow {
    pub(crate) pool: PgPool,
    pub(crate) sealer: Option<Arc<Sealer>>,
    pub(crate) starter: Starter,
}

#[async_trait]
impl Action for RunNow {
    fn name(&self) -> &'static str {
        "backups.run-now"
    }

    fn description(&self) -> &'static str {
        "Back up a database now to one of this workspace's destinations: the dump runs on the database's own target, is encrypted there to the workspace's backup key and uploaded straight to the bucket; Ever One then verifies the whole object. Answers the backup's id; its status goes running, uploaded, verified."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "subject": { "type": "string", "maxLength": 64, "description": "The database (`res_…`)." },
                "destination": { "type": "string", "maxLength": 64, "description": "The destination (`bkd_…`)." },
                "trigger": { "type": "string", "enum": ["manual", "pre-change"],
                             "description": "`pre-change` when another change waits for it (default `manual`)." }
            },
            "required": ["subject", "destination"],
            "additionalProperties": false
        })
    }

    fn permission(&self) -> &'static str {
        crate::WRITE
    }

    fn destructive(&self) -> bool {
        false
    }

    async fn run(&self, cx: &ActionContext, input: Value) -> Result<Value, OneError> {
        let subject = input["subject"].as_str().unwrap_or_default().to_owned();
        let destination = input["destination"].as_str().unwrap_or_default().to_owned();
        let trigger = input["trigger"].as_str().unwrap_or("manual").to_owned();
        let workspace = cx.workspace.to_string();
        let held: Option<String> = sqlx::query_scalar(
            "SELECT id FROM p_backups.destinations
              WHERE id = $1 AND workspace_id = $2 AND deleted_at IS NULL",
        )
        .bind(&destination)
        .bind(&workspace)
        .fetch_optional(&self.pool)
        .await
        .map_err(OneError::internal)?;
        if held.is_none() {
            return Err(OneError::not_found("unknown-backup-destination"));
        }
        let key =
            crate::keys::active(&self.pool, self.sealer.as_deref(), Some(cx.workspace)).await?;
        let backup = format!("bk_{}", ulid::Ulid::new().to_string().to_lowercase());
        let mut tx = self.pool.begin().await.map_err(OneError::internal)?;
        sqlx::query(
            "INSERT INTO p_backups.backups
               (id, workspace_id, subject_kind, subject_id, subject, trigger, status,
                destination_id, key_id)
             VALUES ($1, $2, 'database', $3, $4, $5, 'running', $6, $7)",
        )
        .bind(&backup)
        .bind(&workspace)
        .bind(&subject)
        .bind(json!({ "kind": "database", "id": subject }))
        .bind(&trigger)
        .bind(&destination)
        .bind(&key.id)
        .execute(&mut *tx)
        .await
        .map_err(OneError::internal)?;
        self.starter
            .start::<BackupRun>(
                &mut tx,
                Some(&format!("backup:{subject}")),
                &State {
                    backup: backup.clone(),
                    workspace: Some(cx.workspace),
                    subject_kind: "database".to_owned(),
                    subject: subject.clone(),
                    destination,
                    key: key.id,
                    object_key: None,
                    upload_id: None,
                    part_size: 0,
                    urls: 0,
                    target: None,
                    run: None,
                    figures: None,
                },
                StartOptions {
                    workspace: Some(cx.workspace),
                    created_by: cx.principal.account().map(|a| a.to_string()),
                    on_conflict: Some(OnConflict::Refuse),
                },
            )
            .await?;
        tx.commit().await.map_err(OneError::internal)?;
        Ok(json!({ "backup": backup, "status": "running", "trigger": trigger }))
    }
}
