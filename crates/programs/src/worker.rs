//! The worker loop (decision 4a): no polling loop. A worker wakes on `NOTIFY one_program_wake`, at
//! the earliest `next_run_at` it knows, when one of its programs parks, and on a sweep every 10 s
//! that claims due rows from anyone (missed notifications, a dead replica's expired leases) and
//! promotes queues whose slot is free.

use std::time::Duration;

use async_trait::async_trait;
use ever_one_core::OneError;
use ever_one_plugin_api::{JobHandler, JobOutcome};
use sqlx::Row as _;
use sqlx::postgres::PgListener;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

use crate::engine::Engine;
use crate::model::ProgramId;
use crate::store::{WAKE_CHANNEL, sql};

/// The sweep interval: the longest a due program waits when its notification is lost.
pub const SWEEP: Duration = Duration::from_secs(10);

/// How a worker runs.
#[derive(Debug, Clone, Copy)]
pub struct WorkerOptions {
    /// Programs driven at once.
    pub concurrency: usize,
    /// The sweep interval.
    pub sweep: Duration,
    /// How often the upkeep runs (the heartbeat and retention, [`crate::upkeep`]).
    pub upkeep: Duration,
}

impl Default for WorkerOptions {
    fn default() -> Self {
        Self {
            concurrency: 16,
            sweep: SWEEP,
            upkeep: crate::upkeep::UPKEEP,
        }
    }
}

/// The job kind that wakes a program through the job queue (payload `{"id": "prg_…"}`): for code
/// that can only enqueue jobs. The program row, not the job, is the source of truth.
pub const RUN_JOB: &str = "programs.run";

/// Runs the worker until `cancel`.
pub async fn run(engine: Engine, options: WorkerOptions, cancel: CancellationToken) {
    let mut listener = listen(&engine).await;
    let mut running: JoinSet<()> = JoinSet::new();
    let mut last_sweep: Option<tokio::time::Instant> = None;
    let mut last_upkeep: Option<tokio::time::Instant> = None;
    let mut upkeep: Option<tokio::task::JoinHandle<()>> = None;
    loop {
        if cancel.is_cancelled() {
            break;
        }
        // The upkeep (heartbeat, retention) runs beside the drives, one pass at a time.
        if last_upkeep.is_none_or(|t| t.elapsed() >= options.upkeep)
            && upkeep
                .as_ref()
                .is_none_or(tokio::task::JoinHandle::is_finished)
        {
            last_upkeep = Some(tokio::time::Instant::now());
            let engine = engine.clone();
            upkeep = Some(tokio::spawn(async move { engine.upkeep().await }));
        }
        if last_sweep.is_none_or(|t| t.elapsed() >= options.sweep) {
            last_sweep = Some(tokio::time::Instant::now());
            if let Err(error) = engine.promote_free_queues().await {
                tracing::warn!(%error, "programs: promoting queues");
            }
            if listener.is_none() {
                listener = listen(&engine).await;
            }
        }
        // Finished drives stay in the set until joined: count only the ones still running.
        while running.try_join_next().is_some() {}
        fill(&engine, &mut running, options.concurrency).await;
        let wait = match engine.next_due().await {
            Ok(Some(at)) => {
                let left = at - engine.now();
                if left.is_positive() {
                    left.unsigned_abs().min(options.sweep)
                } else {
                    Duration::ZERO
                }
            }
            Ok(None) => options.sweep,
            Err(error) => {
                tracing::warn!(%error, "programs: reading the next due time");
                options.sweep
            }
        }
        .min(
            options
                .sweep
                .saturating_sub(last_sweep.map_or(Duration::ZERO, |t| t.elapsed())),
        );
        tokio::select! {
            () = cancel.cancelled() => break,
            () = tokio::time::sleep(wait) => {}
            Some(_) = running.join_next(), if !running.is_empty() => {}
            woken = recv(listener.as_mut()), if listener.is_some() => match woken {
                Some(id) => {
                    if running.len() < options.concurrency
                        && let Ok(id) = ProgramId::parse(&id)
                    {
                        let engine = engine.clone();
                        running.spawn(async move {
                            if let Err(error) = engine.run_program(&id).await {
                                tracing::warn!(program = %id, %error, "programs: running a woken program");
                            }
                        });
                    }
                }
                None => listener = None,
            },
        }
    }
    // Let the steps under way finish briefly; whatever is cut off is retried after its lease.
    let _ = tokio::time::timeout(Duration::from_secs(10), async {
        while running.join_next().await.is_some() {}
    })
    .await;
    if let Some(upkeep) = upkeep {
        upkeep.abort();
    }
}

/// Claims due programs while there is room.
async fn fill(engine: &Engine, running: &mut JoinSet<()>, concurrency: usize) {
    while running.len() < concurrency {
        match engine.claim_due().await {
            Ok(Some(claimed)) => {
                let engine = engine.clone();
                running.spawn(async move {
                    engine.drive(claimed).await;
                });
            }
            Ok(None) => return,
            Err(error) => {
                tracing::warn!(%error, "programs: claiming");
                return;
            }
        }
    }
}

/// Listens on a connection of its own beside the engine's pool ([`ever_one_db::listener`]): a
/// listener taken from the pool would hold one of its connections for good, and the worker's core
/// pool may hold only three (an event consumers' pass needs two at once).
async fn listen(engine: &Engine) -> Option<PgListener> {
    let mut listener = match ever_one_db::listener(engine.pool()).await {
        Ok(l) => l,
        Err(error) => {
            tracing::warn!(%error, "programs: cannot LISTEN; the sweep wakes programs");
            return None;
        }
    };
    if let Err(error) = listener.listen(WAKE_CHANNEL).await {
        tracing::warn!(%error, "programs: cannot LISTEN; the sweep wakes programs");
        return None;
    }
    Some(listener)
}

/// The next notification's program id; `None` when the listening connection failed (the sweep
/// covers what it missed, and the loop reconnects).
async fn recv(listener: Option<&mut PgListener>) -> Option<String> {
    let listener = listener?;
    match listener.recv().await {
        Ok(n) => Some(n.payload().to_owned()),
        Err(error) => {
            tracing::warn!(%error, "programs: the LISTEN connection failed");
            None
        }
    }
}

impl Engine {
    /// The earliest future `next_run_at` among this worker's kinds.
    ///
    /// # Errors
    /// A storage failure.
    pub(crate) async fn next_due(&self) -> Result<Option<time::OffsetDateTime>, OneError> {
        let row = sqlx::query(
            "SELECT next_run_at FROM one_program
              WHERE status IN ('running', 'waiting') AND next_run_at > $1 AND kind = ANY($2)
              ORDER BY next_run_at LIMIT 1",
        )
        .bind(self.now())
        .bind(self.kinds())
        .fetch_optional(self.pool())
        .await
        .map_err(sql)?;
        row.map(|r| r.try_get("next_run_at").map_err(sql))
            .transpose()
    }

    /// Promotes the head of every queue whose group slot is free (a promotion lost with a crash
    /// between an end and its commit cannot happen — they share a transaction — but a queued row
    /// written while the slot was being freed can).
    ///
    /// # Errors
    /// A storage failure.
    pub async fn promote_free_queues(&self) -> Result<usize, OneError> {
        let free = sqlx::query(
            "SELECT DISTINCT q.subject, q.queued_group FROM one_program q
              WHERE q.wait_reason = 'queued' AND q.status = 'waiting'
                AND NOT EXISTS (SELECT 1 FROM one_program a
                                 WHERE a.subject = q.subject AND a.exclusive_group = q.queued_group
                                   AND a.status IN ('running', 'waiting'))
              LIMIT 100",
        )
        .fetch_all(self.pool())
        .await
        .map_err(sql)?;
        let mut promoted = 0;
        for r in &free {
            let subject: String = r.try_get("subject").map_err(sql)?;
            let group: String = r.try_get("queued_group").map_err(sql)?;
            // One queue's failure (another worker promoting it at the same moment trips the
            // unique index) does not hold back the others.
            match self.promote_one(&subject, &group).await {
                Ok(true) => promoted += 1,
                Ok(false) => {}
                Err(error) => {
                    tracing::debug!(%error, subject, group, "programs: promoting a queue");
                }
            }
        }
        Ok(promoted)
    }

    async fn promote_one(&self, subject: &str, group: &str) -> Result<bool, OneError> {
        let mut tx = self.pool().begin().await.map_err(sql)?;
        let id = self.promote(&mut tx, subject, group, self.now()).await?;
        if let Some(id) = &id {
            crate::store::notify(&mut tx, std::slice::from_ref(id)).await?;
        }
        tx.commit().await.map_err(sql)?;
        Ok(id.is_some())
    }
}

/// The `programs.run` job: wakes one program through the job queue.
pub struct RunJob {
    engine: Engine,
}

impl RunJob {
    /// The handler for `engine`.
    #[must_use]
    pub const fn new(engine: Engine) -> Self {
        Self { engine }
    }
}

#[async_trait]
impl JobHandler for RunJob {
    fn kind(&self) -> &'static str {
        RUN_JOB
    }

    async fn run(&self, payload: serde_json::Value) -> JobOutcome {
        let Some(id) = payload.get("id").and_then(serde_json::Value::as_str) else {
            return JobOutcome::Park("a programs.run job without an id".to_owned());
        };
        let Ok(id) = ProgramId::parse(id) else {
            return JobOutcome::Park("a programs.run job with a malformed id".to_owned());
        };
        match self.engine.run_program(&id).await {
            // Not due or held by another worker: the row decides; nothing to retry.
            Ok(_) => JobOutcome::Done,
            Err(error) => JobOutcome::Retry(error.to_string()),
        }
    }
}
