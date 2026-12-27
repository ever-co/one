//! `ever-one worker`: the outbox dispatcher, the job queue, the schedules (on an interval, and on
//! cron, spec 040 decision 6), the program engine's worker (spec 023) and the core's upkeep
//! (`housekeeping`).

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context as _;
use ever_one_core::JobSpec;
use ever_one_db::PgPool;
use ever_one_plugin_api::{CronSchedule, EventConsumer, JobHandler, JobOutcome, Schedule};
use ever_one_plugin_host::PluginHost;
use ever_one_realtime::{Dispatcher, Hub, PublicProjection};
use ever_one_schedule_api::{Cron, Zone};
use tokio_util::sync::CancellationToken;

use crate::config::Config;
use crate::replica::{Hold, Replica};

/// Every job handler and schedule the started plugins contributed, and the program engine.
#[derive(Clone, Default)]
pub(crate) struct Jobs {
    handlers: Arc<HashMap<&'static str, Arc<dyn JobHandler>>>,
    schedules: Arc<Vec<Schedule>>,
    /// The cron schedules, parsed; one a plugin got wrong is left out (and logged).
    crons: Arc<Vec<CronEntry>>,
    pub(crate) consumers: Arc<Vec<Arc<dyn EventConsumer>>>,
    /// The program engine (spec 023), when the composition has one.
    pub(crate) programs: Option<ever_one_programs::Engine>,
    /// This process in `one_replica`: the consumer passes hold before what another build on the
    /// stream wants (spec 056 decision 28a).
    pub(crate) replica: Arc<Replica>,
}

/// Every durable consumer the started plugins contributed, for a process that runs none but records
/// what they want (`serve` without a worker, spec 056 decision 28a).
pub(crate) fn consumers_of(host: &PluginHost) -> Vec<Arc<dyn EventConsumer>> {
    host.plugins()
        .flat_map(|plugin| plugin.event_consumers())
        .collect()
}

impl Jobs {
    pub(crate) fn from_host(host: &PluginHost) -> Self {
        let mut handlers: HashMap<&'static str, Arc<dyn JobHandler>> = HashMap::new();
        let mut schedules = Vec::new();
        let mut crons = Vec::new();
        let mut consumers = Vec::new();
        for plugin in host.plugins() {
            for handler in plugin.job_handlers() {
                handlers.insert(handler.kind(), handler);
            }
            schedules.extend(plugin.schedules());
            crons.extend(plugin.cron_schedules());
            consumers.extend(plugin.event_consumers());
        }
        let programs = host
            .resources()
            .get::<crate::programs::Runtime>()
            .map(|r| r.0);
        if let Some(engine) = &programs {
            // `programs.run`: a wake-up through the job queue, for code that can only enqueue.
            let run: Arc<dyn JobHandler> =
                Arc::new(ever_one_programs::worker::RunJob::new(engine.clone()));
            handlers.insert(run.kind(), run);
        }
        let (schedules, crons, unhandled) =
            handled_only(schedules, crons, |kind| handlers.contains_key(kind));
        for kind in unhandled {
            tracing::warn!(
                kind,
                "a schedule is left out: no job handler of this process runs its kind"
            );
        }
        let (crons, refused) = cron_entries(crons);
        for (kind, error) in refused {
            tracing::error!(kind, %error, "a cron schedule is refused: it never runs");
        }
        Self {
            handlers: Arc::new(handlers),
            schedules: Arc::new(schedules),
            crons: Arc::new(crons),
            consumers: Arc::new(consumers),
            replica: Arc::new(Replica::new()),
            programs,
        }
    }

    pub(crate) fn kinds(&self) -> Vec<String> {
        self.handlers.keys().map(|k| (*k).to_owned()).collect()
    }

    /// A handler by kind (tests run scheduled jobs on demand).
    #[cfg(test)]
    pub(crate) fn handler(&self, kind: &str) -> Option<Arc<dyn JobHandler>> {
        self.handlers.get(kind).cloned()
    }
}

/// The schedules and cron schedules whose kind a handler of this process runs, and the kinds of the
/// others. The job loop claims only its handlers' kinds, so another schedule's jobs would pile up
/// in the queue unclaimed: a dormant plugin's schedule without its handler, 12 rows an hour from a
/// 5-minute one. A worker whose plugin is active enqueues them; the dedupe key keeps that to one
/// job per slot between workers.
fn handled_only(
    schedules: Vec<Schedule>,
    crons: Vec<CronSchedule>,
    handled: impl Fn(&str) -> bool,
) -> (Vec<Schedule>, Vec<CronSchedule>, Vec<&'static str>) {
    let (schedules, left): (Vec<_>, Vec<_>) = schedules.into_iter().partition(|s| handled(s.kind));
    let (crons, left_crons): (Vec<_>, Vec<_>) = crons.into_iter().partition(|c| handled(c.kind));
    let unhandled = left
        .iter()
        .map(|s| s.kind)
        .chain(left_crons.iter().map(|c| c.kind))
        .collect();
    (schedules, crons, unhandled)
}

/// Runs the dispatcher, the job loop and the schedules until cancelled.
pub(crate) async fn run(
    pool: PgPool,
    projection: PublicProjection,
    jobs: Jobs,
    cancel: CancellationToken,
) {
    // The dispatcher marks rows delivered (and feeds the outbox-lag metric). Live delivery to
    // browsers is the serving processes' LISTEN fan-out (`fanout.rs`), so the dispatcher publishes
    // into a private hub nobody subscribes to — never the serving hub, which would double events.
    let dispatcher = Dispatcher::new(
        ever_one_db::PgOutboxSource::new(pool.clone()),
        Hub::new(),
        projection,
    );
    let dispatch = dispatcher.run(Duration::from_millis(50), cancel.clone());
    let work = job_loop(pool.clone(), jobs.clone(), cancel.clone());
    let schedule = schedule_loop(pool.clone(), jobs.clone(), cancel.clone());
    let cron = cron_loop(pool.clone(), jobs.clone(), cancel.clone());
    let upkeep = crate::housekeeping::run(pool.clone(), cancel.clone());
    // Durable programs (spec 023): wake-ups by LISTEN/NOTIFY, the earliest due, a 10 s sweep.
    let programs = {
        let (engine, cancel) = (jobs.programs.clone(), cancel.clone());
        async move {
            match engine {
                Some(engine) => {
                    ever_one_programs::worker::run(
                        engine,
                        ever_one_programs::worker::WorkerOptions::default(),
                        cancel,
                    )
                    .await;
                }
                None => cancel.cancelled().await,
            }
        }
    };
    let consume = consumer_loop(pool, jobs, cancel);
    tokio::join!(dispatch, work, schedule, cron, upkeep, consume, programs);
}

/// Feeds committed events to every durable consumer, each with its own cursor. A failing
/// consumer stops at the failing event and is retried on the next pass; the others carry on.
async fn consumer_loop(pool: PgPool, jobs: Jobs, cancel: CancellationToken) {
    if jobs.consumers.is_empty() {
        cancel.cancelled().await;
        return;
    }
    loop {
        let mut busy = false;
        for consumer in jobs.consumers.iter() {
            match consume_as(
                &pool,
                consumer.as_ref(),
                WhenBusy::Skip,
                Some(jobs.replica.as_ref()),
            )
            .await
            {
                Ok(n) => busy |= n > 0,
                Err(error) => {
                    tracing::warn!(consumer = consumer.name(), %error, "consumer pass failed");
                }
            }
        }
        if cancel.is_cancelled() {
            return;
        }
        if !busy {
            tokio::select! {
                () = tokio::time::sleep(Duration::from_millis(250)) => {},
                () = cancel.cancelled() => return,
            }
        }
    }
}

/// How many failures, over at least how long, make an event poison for a consumer.
const POISON_ATTEMPTS: i32 = 8;
const POISON_AFTER_SECS: i64 = 120;

/// Counts a consumer's failure on an event; `true` when the event is now dead-lettered (the
/// consumer should move past it), `false` to retry it.
async fn dead_letter(
    conn: &mut sqlx::PgConnection,
    consumer: &str,
    event: &ever_one_core::Event,
    error: &str,
) -> anyhow::Result<bool> {
    let row = sqlx::query(
        "INSERT INTO one_consumer_failures (consumer, event_id, event_type, last_error)
         VALUES ($1, $2, $3, $4)
         ON CONFLICT (consumer, event_id) DO UPDATE
           SET attempts = one_consumer_failures.attempts + 1, last_error = EXCLUDED.last_error,
               last_failed_at = now()
         RETURNING attempts, first_failed_at < now() - make_interval(secs => $5::bigint) AS old",
    )
    .bind(consumer)
    .bind(event.id.to_string())
    .bind(&event.event_type)
    .bind(error.chars().take(2000).collect::<String>())
    .bind(POISON_AFTER_SECS)
    .fetch_one(&mut *conn)
    .await?;
    let attempts: i32 = sqlx::Row::try_get(&row, "attempts")?;
    let old: bool = sqlx::Row::try_get(&row, "old")?;
    if attempts >= POISON_ATTEMPTS && old {
        sqlx::query(
            "UPDATE one_consumer_failures SET dead_at = now() WHERE consumer = $1 AND event_id = $2",
        )
        .bind(consumer)
        .bind(event.id.to_string())
        .execute(&mut *conn)
        .await?;
        tracing::error!(
            consumer,
            event = %event.id,
            event_type = %event.event_type,
            attempts,
            error,
            "event dead-lettered: the consumer moves past it"
        );
        return Ok(true);
    }
    Ok(false)
}

/// What a pass does when another worker is already on the same consumer.
#[derive(Clone, Copy)]
pub(crate) enum WhenBusy {
    /// Leave it this pass: the worker loop moves on to the next consumer.
    Skip,
    /// Wait for the other pass to finish (tests draining to a known point).
    #[cfg(test)]
    Wait,
}

/// [`consume_as`] as no replica in particular: a test's pass, which holds before nothing.
#[cfg(test)]
pub(crate) async fn consume_once(
    pool: &PgPool,
    consumer: &dyn EventConsumer,
    when_busy: WhenBusy,
) -> anyhow::Result<usize> {
    consume_as(pool, consumer, when_busy, None).await
}

/// One pass of one durable consumer, under a lock on the consumer's name: every worker sharing the
/// database (and every test app sharing it) runs a given consumer one pass at a time, so none hands
/// it the same event twice. Run as replica `me`, it stops before an event it does not want that a
/// live replica of another build wants (spec 056 decision 28a). The events it moved past: 0 when
/// it is caught up, or held before the first event it read.
///
/// The lock lives in a transaction of its own that touches no table, and the cursor and the events
/// are read and written outside it, one statement at a time. Nothing a migration or an outbox
/// insert waits for is held while the handlers run, and a transaction cut short (a timeout, a
/// pooler) loses only the lock, never the pass's progress. A worker that dies mid-pass drops its
/// connection, which ends the transaction and frees the lock.
pub(crate) async fn consume_as(
    pool: &PgPool,
    consumer: &dyn EventConsumer,
    when_busy: WhenBusy,
    me: Option<&Replica>,
) -> anyhow::Result<usize> {
    let mut lock = pool.begin().await?;
    if !lock_consumer(&mut lock, consumer.name(), when_busy).await? {
        return Ok(0);
    }
    let outcome = consume_locked(pool, consumer, me).await;
    if let Err(error) = lock.commit().await {
        // The pass's progress is already recorded; only its exclusivity may have lapsed.
        tracing::warn!(consumer = consumer.name(), %error, "consumer lock ended early");
    }
    outcome
}

/// Takes the consumer's transaction-scoped advisory lock. `false` when `Skip` found it held.
async fn lock_consumer(
    conn: &mut sqlx::PgConnection,
    consumer: &str,
    when_busy: WhenBusy,
) -> anyhow::Result<bool> {
    match when_busy {
        WhenBusy::Skip => {
            let row = sqlx::query(
                "SELECT pg_try_advisory_xact_lock(hashtextextended('one-consumer|' || $1, 0)) AS held",
            )
            .bind(consumer)
            .fetch_one(&mut *conn)
            .await?;
            Ok(sqlx::Row::try_get(&row, "held")?)
        }
        #[cfg(test)]
        WhenBusy::Wait => {
            sqlx::query("SET LOCAL lock_timeout = '60s'")
                .execute(&mut *conn)
                .await?;
            sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended('one-consumer|' || $1, 0))")
                .bind(consumer)
                .execute(&mut *conn)
                .await
                .context("waiting for another pass of this consumer")?;
            Ok(true)
        }
    }
}

/// The pass itself. Each step borrows a connection only for its own statements, so none is held
/// while a handler runs.
async fn consume_locked(
    pool: &PgPool,
    consumer: &dyn EventConsumer,
    me: Option<&Replica>,
) -> anyhow::Result<usize> {
    let rows = {
        let mut conn = pool.acquire().await?;
        let cursor =
            if let Some(cursor) = ever_one_db::consumer_offset(&mut conn, consumer.name()).await? {
                cursor
            } else {
                // A new consumer starts at "now": it handles what happens from here on.
                let start = ever_one_db::consumer_start(&mut conn).await?;
                ever_one_db::set_consumer_offset(&mut conn, consumer.name(), &start).await?;
                start
            };
        let mut rows = ever_one_db::read_after(&mut conn, &cursor, 128).await?;
        if rows.is_empty() && ever_one_db::cursor_ahead(&mut conn, &cursor).await? {
            anyhow::bail!(
                "the cursor is ahead of this database's transactions (restored from a dump, or \
                 moved by replication?): no new event would ever reach this consumer; the \
                 steps are on `cursor_ahead` in crates/db/src/outbox.rs"
            );
        }
        if let Some(me) = me {
            hold_for_others(&mut conn, me, consumer, &mut rows).await?;
        }
        rows
    };
    // The events the consumer wants, each with the position just before it: where the cursor
    // stays when that event fails.
    let mut events = Vec::new();
    let mut before = Vec::new();
    let mut last: Option<&ever_one_db::ConsumerCursor> = None;
    for (at, row) in &rows {
        if consumer.wants(&row.event_type) {
            events.push(ever_one_core::Event::new(
                row.id,
                row.seq.unsigned_abs(),
                row.topic.clone(),
                row.event_type.clone(),
                row.created_at,
                row.data.clone(),
            ));
            before.push(last);
        }
        last = Some(at);
    }
    // The consumer takes the pass at once (`handle_batch`). A failure is retried (the cursor stays
    // before it) until the event is dead-lettered; then it is recorded and the consumer goes on
    // with the events after it.
    let mut from = 0;
    while from < events.len() {
        let Err(failed) = consumer.handle_batch(&events[from..]).await else {
            break;
        };
        let index = (from + failed.index).min(events.len() - 1);
        let event = &events[index];
        let error = failed.error.to_string();
        // The handler's error stays in the message if recording it fails.
        let mut conn = pool
            .acquire()
            .await
            .with_context(|| format!("recording a failed event ({error})"))?;
        if !dead_letter(&mut conn, consumer.name(), event, &error).await? {
            if let Some(at) = before[index] {
                ever_one_db::set_consumer_offset(&mut conn, consumer.name(), at).await?;
            }
            return Err(anyhow::anyhow!(error));
        }
        from = index + 1;
    }
    if let Some(at) = last {
        let mut conn = pool.acquire().await?;
        ever_one_db::set_consumer_offset(&mut conn, consumer.name(), at).await?;
    }
    Ok(rows.len())
}

/// Spec 056 decision 28a: cuts the pass's `rows` before the first event `consumer` does not want
/// that a live replica of another build wants for a consumer of the same name. During a rolling
/// upgrade that is an event of a type this build does not know: the other build's pass routes it,
/// and this one goes on once it has. Asked only when the pass read an event it does not want.
///
/// The hold lasts at most the replica's bound (`ONE_CONSUMER_HOLD_MAX`), from the first pass that
/// stopped before the event. Past it, the pass moves past the event, records it in
/// `one_consumer_passed`, and holds no more for that type until another replica wants it; its later
/// events of that type are passed and recorded at once. A leftover replica of an old build, or one
/// whose build never runs a worker, so holds the stream up for the bound, not for as long as it
/// beats.
async fn hold_for_others(
    conn: &mut sqlx::PgConnection,
    me: &Replica,
    consumer: &dyn EventConsumer,
    rows: &mut Vec<(ever_one_db::ConsumerCursor, ever_one_db::OutboxRow)>,
) -> anyhow::Result<()> {
    if rows.iter().all(|(_, row)| consumer.wants(&row.event_type)) {
        return Ok(());
    }
    let others = crate::replica::others_want(conn, me, consumer.name()).await?;
    let name = consumer.name();
    // The events this pass moves past although another build wants them: each with how long the
    // pass held before it, when that is what ended (`None`: a type it had given up already).
    let mut passed = Vec::new();
    let mut cut = None;
    for (at, (_, row)) in rows.iter().enumerate() {
        if consumer.wants(&row.event_type) {
            continue;
        }
        let Some(wanted) = others.get(&row.event_type) else {
            continue;
        };
        if me.gave_up(name, &row.event_type, &wanted.replicas) {
            passed.push((at, None));
            continue;
        }
        let event = row.id.to_string();
        match me.hold(name, &event) {
            Hold::First => {
                tracing::warn!(
                    consumer = name,
                    event = %event,
                    event_type = %row.event_type,
                    builds = %wanted.builds.join(", "),
                    "this build does not know the event's type and another build on the stream \
                     does: the consumer waits before it until that build's pass takes it (a \
                     rolling upgrade), for at most ONE_CONSUMER_HOLD_MAX"
                );
                cut = Some(at);
                break;
            }
            Hold::Waiting => {
                cut = Some(at);
                break;
            }
            Hold::Over(held) => {
                me.give_up(name, &row.event_type, &wanted.replicas);
                passed.push((at, Some(held)));
            }
        }
    }
    for (at, held) in passed {
        let row = &rows[at].1;
        let event = row.id.to_string();
        let builds = others
            .get(&row.event_type)
            .map(|wanted| wanted.builds.join(", "))
            .unwrap_or_default();
        let first = crate::replica::passed(conn, name, &event, &row.event_type, &builds).await?;
        if let (true, Some(held)) = (first, held) {
            tracing::error!(
                consumer = name,
                event = %event,
                event_type = %row.event_type,
                builds = %builds,
                waited_secs = held.as_secs(),
                "no build that knows the event's type took it within ONE_CONSUMER_HOLD_MAX: the \
                 consumer moves past it unhandled (one_consumer_passed), and passes that type's \
                 later events at once until another replica wants it"
            );
        }
    }
    if let Some(at) = cut {
        rows.truncate(at);
    }
    Ok(())
}

async fn job_loop(pool: PgPool, jobs: Jobs, cancel: CancellationToken) {
    let kinds = jobs.kinds();
    if kinds.is_empty() {
        cancel.cancelled().await;
        return;
    }
    loop {
        if cancel.is_cancelled() {
            return;
        }
        let worked = match work_once(&pool, &jobs, &kinds).await {
            Ok(worked) => worked,
            Err(error) => {
                tracing::warn!(%error, "job pass failed");
                false
            }
        };
        if !worked {
            tokio::select! {
                () = tokio::time::sleep(Duration::from_millis(250)) => {},
                () = cancel.cancelled() => return,
            }
        }
    }
}

pub(crate) async fn work_once(
    pool: &PgPool,
    jobs: &Jobs,
    kinds: &[String],
) -> anyhow::Result<bool> {
    let mut conn = pool.acquire().await?;
    let Some(job) = ever_one_db::claim_job(&mut conn, kinds).await? else {
        return Ok(false);
    };
    let Some(handler) = jobs.handlers.get(job.kind.as_str()) else {
        ever_one_db::park_job(&mut conn, job.id, "no handler for this kind").await?;
        return Ok(true);
    };
    let outcome = handler.run(job.payload.clone()).await;
    match outcome {
        JobOutcome::Done => match handler.done_payload(&job.payload) {
            Some(kept) => ever_one_db::complete_job_keeping(&mut conn, job.id, &kept).await?,
            None => ever_one_db::complete_job(&mut conn, job.id).await?,
        },
        JobOutcome::Retry(error) if job.attempts < handler.max_attempts() => {
            tracing::warn!(kind = %job.kind, id = job.id, %error, "job will retry");
            ever_one_db::release_job_with_backoff(&mut conn, job.id, job.attempts, &error).await?;
        }
        JobOutcome::Retry(error) | JobOutcome::Park(error) => {
            tracing::error!(kind = %job.kind, id = job.id, %error, "job parked");
            ever_one_db::park_job(&mut conn, job.id, &error).await?;
        }
    }
    Ok(true)
}

/// Enqueues each schedule's job once per interval. The dedupe key is the schedule's kind plus the
/// interval slot, so several workers enqueue each run exactly once between them.
async fn schedule_loop(pool: PgPool, jobs: Jobs, cancel: CancellationToken) {
    if jobs.schedules.is_empty() {
        cancel.cancelled().await;
        return;
    }
    loop {
        let now = time::OffsetDateTime::now_utc().unix_timestamp();
        for schedule in jobs.schedules.iter() {
            let every = i64::try_from(schedule.every.as_secs().max(1)).unwrap_or(i64::MAX);
            let slot = now / every;
            let key = format!("schedule:{}:{slot}", schedule.kind);
            if let Ok(mut conn) = pool.acquire().await {
                let spec = JobSpec::now(schedule.kind, schedule.payload.clone());
                if let Err(error) = ever_one_db::enqueue_job_once(&mut conn, &spec, &key).await {
                    tracing::warn!(%error, kind = schedule.kind, "schedule enqueue failed");
                }
            }
        }
        tokio::select! {
            () = tokio::time::sleep(Duration::from_secs(15)) => {},
            () = cancel.cancelled() => return,
        }
    }
}

/// A plugin's cron schedule with its expression and zone parsed.
#[derive(Debug, Clone)]
pub(crate) struct CronEntry {
    schedule: CronSchedule,
    cron: Cron,
    zone: Zone,
}

impl CronEntry {
    fn deadline(&self) -> time::Duration {
        time::Duration::try_from(self.schedule.starting_deadline).unwrap_or(time::Duration::ZERO)
    }
}

/// The schedules whose expression and zone parse, and the others with why.
pub(crate) fn cron_entries(
    schedules: Vec<CronSchedule>,
) -> (
    Vec<CronEntry>,
    Vec<(&'static str, ever_one_schedule_api::CronError)>,
) {
    let (mut kept, mut refused) = (Vec::new(), Vec::new());
    for schedule in schedules {
        let parsed = Cron::parse(&schedule.cron).and_then(|cron| {
            let zone = schedule
                .timezone
                .as_deref()
                .map_or(Ok(Zone::UTC), Zone::parse)?;
            Ok((cron, zone))
        });
        match parsed {
            Ok((cron, zone)) => kept.push(CronEntry {
                schedule,
                cron,
                zone,
            }),
            Err(error) => refused.push((schedule.kind, error)),
        }
    }
    (kept, refused)
}

/// Where one cron schedule stands in one worker: the next occurrence it has not handed out.
#[derive(Debug, Clone)]
pub(crate) struct CronCursor {
    entry: CronEntry,
    next: Option<time::OffsetDateTime>,
}

/// What a cursor says at an instant: the occurrence to enqueue (the newest one due, when it is
/// within the starting deadline), where the cursor goes once it is enqueued, and how many due
/// occurrences it passes over.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct CronDue {
    pub(crate) at: Option<time::OffsetDateTime>,
    next: Option<time::OffsetDateTime>,
    pub(crate) passed_over: u32,
}

impl CronCursor {
    /// A worker starting at `now`: an occurrence up to the starting deadline before it is due.
    pub(crate) fn start(entry: CronEntry, now: time::OffsetDateTime) -> Self {
        let next = entry.cron.next_after(now - entry.deadline(), entry.zone);
        Self { entry, next }
    }

    /// What is due at `now`; nothing moves until [`Self::advance`].
    pub(crate) fn due(&self, now: time::OffsetDateTime) -> CronDue {
        let (mut newest, mut next, mut passed_over) = (None, self.next, 0_u32);
        while let Some(t) = next {
            if t > now {
                break;
            }
            if newest.is_some() {
                passed_over = passed_over.saturating_add(1);
            }
            newest = Some(t);
            next = self.entry.cron.next_after(t, self.entry.zone);
        }
        let at = match newest {
            Some(t) if now - t <= self.entry.deadline() => Some(t),
            Some(_) => {
                passed_over = passed_over.saturating_add(1);
                None
            }
            None => None,
        };
        CronDue {
            at,
            next,
            passed_over,
        }
    }

    /// Moves past what `due` handed out.
    pub(crate) fn advance(&mut self, due: &CronDue) {
        self.next = due.next;
    }

    /// The job kind.
    pub(crate) fn kind(&self) -> &'static str {
        self.entry.schedule.kind
    }
}

/// The queue's dedupe key of `kind`'s occurrence at `at`.
pub(crate) fn cron_key(kind: &str, at: time::OffsetDateTime) -> String {
    format!("cron:{}", ever_one_schedule_api::key(kind, at))
}

/// The payload of a job for the occurrence at `at`: an object gets `occurrence`.
fn cron_payload(payload: &serde_json::Value, at: time::OffsetDateTime) -> serde_json::Value {
    let mut payload = payload.clone();
    if let Some(fields) = payload.as_object_mut() {
        let when = at
            .format(&time::format_description::well_known::Rfc3339)
            .unwrap_or_default();
        fields.insert("occurrence".into(), serde_json::Value::String(when));
    }
    payload
}

/// One pass at `now`: each cursor's due occurrence enqueued once across every worker (the dedupe
/// key is the occurrence's). Answers how many this worker enqueued; an occurrence another worker
/// enqueued first counts for none. A failed enqueue leaves the cursor where it was, to try again.
pub(crate) async fn cron_pass(
    pool: &PgPool,
    cursors: &mut [CronCursor],
    now: time::OffsetDateTime,
) -> usize {
    let mut enqueued = 0;
    for cursor in cursors.iter_mut() {
        let due = cursor.due(now);
        if due.passed_over > 0 {
            tracing::warn!(
                kind = cursor.kind(),
                passed_over = due.passed_over,
                "cron occurrences passed over: past their starting deadline"
            );
        }
        let Some(at) = due.at else {
            cursor.advance(&due);
            continue;
        };
        let spec = JobSpec::now(
            cursor.kind(),
            cron_payload(&cursor.entry.schedule.payload, at),
        );
        let result = match pool.acquire().await {
            Ok(mut conn) => {
                ever_one_db::enqueue_job_once(&mut conn, &spec, &cron_key(cursor.kind(), at))
                    .await
                    .map_err(|e| e.to_string())
            }
            Err(e) => Err(e.to_string()),
        };
        match result {
            Ok(id) => {
                enqueued += usize::from(id.is_some());
                cursor.advance(&due);
            }
            Err(error) => {
                tracing::warn!(%error, kind = cursor.kind(), "cron enqueue failed");
            }
        }
    }
    enqueued
}

/// Enqueues each cron schedule's occurrences ([`cron_pass`]) every 15 seconds, or sooner when an
/// occurrence is due sooner.
async fn cron_loop(pool: PgPool, jobs: Jobs, cancel: CancellationToken) {
    if jobs.crons.is_empty() {
        cancel.cancelled().await;
        return;
    }
    let now = time::OffsetDateTime::now_utc();
    let mut cursors: Vec<CronCursor> = jobs
        .crons
        .iter()
        .map(|entry| CronCursor::start(entry.clone(), now))
        .collect();
    loop {
        cron_pass(&pool, &mut cursors, time::OffsetDateTime::now_utc()).await;
        let now = time::OffsetDateTime::now_utc();
        let soonest = cursors
            .iter()
            .filter_map(|c| c.next)
            .min()
            .map_or(Duration::from_secs(15), |t| {
                Duration::try_from(t - now).unwrap_or_default()
            });
        let wait = soonest.clamp(Duration::from_secs(1), Duration::from_secs(15));
        tokio::select! {
            () = tokio::time::sleep(wait) => {},
            () = cancel.cancelled() => return,
        }
    }
}

/// `ever-one worker` on its own.
pub(crate) async fn run_standalone(config: Config) -> anyhow::Result<()> {
    let assembled = crate::app::assemble(&config).await.context("assemble")?;
    let cancel = CancellationToken::new();
    let jobs = Jobs::from_host(&assembled.composition.host);
    // Spec 056 decisions 27 and 28a: in `one_replica` before it works.
    let beat = crate::replica::start(
        Arc::clone(&jobs.replica),
        assembled.state.pool.clone(),
        "worker",
        Arc::clone(&jobs.consumers),
        cancel.clone(),
    )
    .await
    .context("register this replica (one_replica)")?;
    let task = tokio::spawn(run(
        assembled.state.pool.clone(),
        assembled.projection.clone(),
        jobs,
        cancel.clone(),
    ));
    tracing::info!("ever-one worker running");
    crate::app::shutdown_signal().await;
    cancel.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), task).await;
    let _ = tokio::time::timeout(Duration::from_secs(2), beat).await;
    Ok(())
}

#[cfg(test)]
mod cron_tests {
    #![allow(
        clippy::unwrap_used,
        reason = "a test: a failed assertion is the failure"
    )]

    use ever_one_plugin_api::CronSchedule;
    use serde_json::json;
    use time::OffsetDateTime;
    use time::format_description::well_known::Rfc3339;

    use super::{CronCursor, cron_entries, cron_key, cron_payload, handled_only};

    fn at(text: &str) -> OffsetDateTime {
        OffsetDateTime::parse(text, &Rfc3339).unwrap()
    }

    fn cursor(cron: &str, zone: Option<&str>, start: &str) -> CronCursor {
        let mut schedule = CronSchedule::new("test.cron", cron, json!({}));
        if let Some(zone) = zone {
            schedule = schedule.in_zone(zone);
        }
        let (mut kept, refused) = cron_entries(vec![schedule]);
        assert!(refused.is_empty(), "{refused:?}");
        CronCursor::start(kept.remove(0), at(start))
    }

    /// A schedule whose kind no handler of this process runs is left out, interval or cron: a
    /// dormant plugin's would enqueue jobs nobody claims. Control: the handled ones are kept.
    #[test]
    fn a_schedule_without_a_handler_in_this_process_is_left_out() {
        let every = |kind| ever_one_plugin_api::Schedule {
            kind,
            every: std::time::Duration::from_secs(300),
            payload: json!({}),
        };
        let (schedules, crons, unhandled) = handled_only(
            vec![every("a.metered"), every("hosting-local.meter")],
            vec![
                CronSchedule::new("a.tick", "* * * * *", json!({})),
                CronSchedule::new("b.dormant", "@daily", json!({})),
            ],
            |kind| ["a.metered", "a.tick"].contains(&kind),
        );
        let kinds: Vec<&str> = schedules.iter().map(|s| s.kind).collect();
        assert_eq!(kinds, ["a.metered"]);
        let kinds: Vec<&str> = crons.iter().map(|c| c.kind).collect();
        assert_eq!(kinds, ["a.tick"]);
        assert_eq!(unhandled, ["hosting-local.meter", "b.dormant"]);
    }

    #[test]
    fn a_schedule_a_plugin_got_wrong_is_refused_with_its_field_and_the_rest_kept() {
        let (kept, refused) = cron_entries(vec![
            CronSchedule::new("a.ok", "*/5 * * * *", json!({})),
            CronSchedule::new("a.bad", "61 * * * *", json!({})),
            CronSchedule::new("a.zone", "@daily", json!({})).in_zone("Mars/Olympus"),
        ]);
        assert_eq!(kept.len(), 1);
        let why: Vec<(&str, &str)> = refused.iter().map(|(k, e)| (*k, e.field)).collect();
        assert_eq!(why, [("a.bad", "minute"), ("a.zone", "timezone")]);
    }

    #[test]
    fn the_newest_occurrence_due_is_handed_out_once_and_the_older_ones_passed_over() {
        let mut c = cursor("*/5 * * * *", None, "2026-01-01T10:02:00Z");
        // Started at 10:02: 10:00 is within the deadline and runs, 09:55 is passed over for it.
        let due = c.due(at("2026-01-01T10:02:00Z"));
        assert_eq!(
            (due.at, due.passed_over),
            (Some(at("2026-01-01T10:00:00Z")), 1)
        );
        c.advance(&due);
        // Nothing more is due before 10:05.
        let due = c.due(at("2026-01-01T10:04:59Z"));
        assert_eq!((due.at, due.passed_over), (None, 0));
        c.advance(&due);
        let due = c.due(at("2026-01-01T10:05:10Z"));
        assert_eq!(due.at, Some(at("2026-01-01T10:05:00Z")));
        c.advance(&due);
        // Handed out once.
        assert_eq!(c.due(at("2026-01-01T10:06:00Z")).at, None);
        // A pause: 10:10 and 10:15 are due at 10:16; only the newest is handed out.
        let due = c.due(at("2026-01-01T10:16:00Z"));
        assert_eq!(
            (due.at, due.passed_over),
            (Some(at("2026-01-01T10:15:00Z")), 1)
        );
    }

    #[test]
    fn a_due_occurrence_stays_until_it_is_advanced_past() {
        let c = cursor("*/5 * * * *", None, "2026-01-01T10:02:00Z");
        let now = at("2026-01-01T10:05:10Z");
        // A failed enqueue does not advance: the next pass hands the same occurrence out.
        assert_eq!(c.due(now), c.due(now));
        assert_eq!(c.due(now).at, Some(at("2026-01-01T10:05:00Z")));
    }

    #[test]
    fn a_worker_that_starts_late_runs_an_occurrence_within_the_deadline_and_not_past_it() {
        // Started at 10:08 with the default 10-minute deadline: 10:00 is still due, 09:55 is not.
        let c = cursor("*/5 * * * *", None, "2026-01-01T10:08:00Z");
        let due = c.due(at("2026-01-01T10:08:00Z"));
        assert_eq!(due.at, Some(at("2026-01-01T10:05:00Z")));
        assert_eq!(due.passed_over, 1, "10:00 is passed over for 10:05");
        // An hourly schedule whose last occurrence is 50 minutes old: nothing runs (control).
        let c = cursor("0 * * * *", None, "2026-01-01T10:50:00Z");
        assert_eq!(c.due(at("2026-01-01T10:50:00Z")).at, None);
    }

    #[test]
    fn a_schedule_is_read_in_its_zone() {
        // 02:30 in Berlin in winter is 01:30 UTC.
        let c = cursor("30 2 * * *", Some("Europe/Berlin"), "2026-01-10T00:00:00Z");
        let due = c.due(at("2026-01-10T01:31:00Z"));
        assert_eq!(due.at, Some(at("2026-01-10T01:30:00Z")));
        // In UTC the same expression is not due yet (control).
        let c = cursor("30 2 * * *", None, "2026-01-10T00:00:00Z");
        assert_eq!(c.due(at("2026-01-10T01:31:00Z")).at, None);
    }

    #[test]
    fn the_key_names_the_kind_and_the_occurrence_and_the_payload_carries_it() {
        let t = at("2026-01-01T10:05:00Z");
        assert_eq!(
            cron_key("backups.tick", t),
            "cron:backups.tick:2026-01-01T10:05:00Z"
        );
        assert_eq!(
            cron_payload(&json!({ "scope": "all" }), t),
            json!({ "scope": "all", "occurrence": "2026-01-01T10:05:00Z" })
        );
        // A payload that is not an object is left as it is.
        assert_eq!(cron_payload(&json!([1]), t), json!([1]));
    }
}
