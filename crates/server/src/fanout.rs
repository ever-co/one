//! Live fan-out for `serve`: every serving process LISTENs on `one_outbox` and publishes each
//! committed event to its **own** hub, so SSE works with any number of `serve` replicas and with a
//! separate `worker` (the worker's dispatcher only marks rows delivered).
//!
//! NOTIFY is delivered after commit, in commit order, so an id that arrives is always readable.
//!
//! Gaps are closed by **transaction id, not row id**: outbox ids are ULIDs taken at insert time,
//! so a slow transaction can commit a *lower* id after a faster one, and "rows after the last id"
//! would skip it. Instead the process keeps a horizon — `pg_snapshot_xmin` of a snapshot taken
//! while it was listening, below which every transaction has finished (and, having finished while
//! we listened, was announced). After the listening connection drops it re-reads every row whose
//! `xid` is at or above that horizon and publishes the ones it has not published yet.

use std::collections::{HashSet, VecDeque};
use std::time::Duration;

use ever_one_db::PgPool;
use ever_one_realtime::{Hub, PublicProjection};
use sqlx::Row;
use sqlx::postgres::PgListener;
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};
use ulid::Ulid;

/// The NOTIFY channel the outbox trigger announces on.
pub(crate) const CHANNEL: &str = "one_outbox";
/// How long to gather a burst of notifications into one read.
const BATCH_WINDOW: Duration = Duration::from_millis(5);
/// Most rows per read.
const BATCH: i64 = 256;
/// How often the horizon advances while listening.
const HORIZON_TICK: Duration = Duration::from_secs(10);
/// How many published ids are remembered to skip duplicates after a catch-up.
const REMEMBER: usize = 16_384;

fn event(row: &sqlx::postgres::PgRow) -> Result<ever_one_core::Event, sqlx::Error> {
    let id: String = row.try_get("id")?;
    let seq: i64 = row.try_get("seq")?;
    Ok(ever_one_core::Event::new(
        Ulid::from_string(&id).map_err(|e| sqlx::Error::Decode(Box::new(e)))?,
        seq.unsigned_abs(),
        row.try_get::<String, _>("topic")?,
        row.try_get::<String, _>("event_type")?,
        row.try_get("created_at")?,
        row.try_get("data")?,
    ))
}

/// Reads the rows behind a set of announced ids, oldest first.
async fn rows_by_id(
    pool: &PgPool,
    ids: &[String],
) -> Result<Vec<ever_one_core::Event>, sqlx::Error> {
    let rows = sqlx::query(
        "SELECT id, seq, topic, event_type, data, created_at FROM one_outbox
         WHERE id = ANY($1) ORDER BY id",
    )
    .bind(ids)
    .fetch_all(pool)
    .await?;
    rows.iter().map(event).collect()
}

/// The oldest transaction still running: every transaction below it has finished.
async fn horizon(pool: &PgPool) -> Result<String, sqlx::Error> {
    sqlx::query("SELECT pg_snapshot_xmin(pg_current_snapshot())::text AS h")
        .fetch_one(pool)
        .await?
        .try_get("h")
}

/// Rows written by transactions at or above `horizon`, after the `(xid, id)` cursor.
async fn rows_since(
    pool: &PgPool,
    horizon: &str,
    after: Option<&(String, String)>,
) -> Result<Vec<(String, ever_one_core::Event)>, sqlx::Error> {
    let rows = sqlx::query(
        // `ORDER BY` names the table's columns: the text form would sort `1000` before `999`.
        "SELECT xid::text AS xid_text, id, seq, topic, event_type, data, created_at FROM one_outbox
         WHERE xid >= $1::xid8
           AND ($2::text IS NULL OR (xid, id) > ($2::xid8, $3::text))
         ORDER BY one_outbox.xid, one_outbox.id LIMIT $4",
    )
    .bind(horizon)
    .bind(after.map(|a| a.0.as_str()))
    .bind(after.map(|a| a.1.as_str()))
    .bind(BATCH)
    .fetch_all(pool)
    .await?;
    rows.iter()
        .map(|r| Ok((r.try_get::<String, _>("xid_text")?, event(r)?)))
        .collect()
}

struct Fanout {
    pool: PgPool,
    hub: Hub,
    projection: PublicProjection,
    /// Below this transaction id, everything committed was announced while we listened.
    horizon: Option<String>,
    recent: VecDeque<String>,
    seen: HashSet<String>,
}

impl Fanout {
    fn publish(&mut self, events: Vec<ever_one_core::Event>) {
        for e in events {
            let id = e.id.to_string();
            if !self.seen.insert(id.clone()) {
                continue;
            }
            self.recent.push_back(id);
            while self.recent.len() > REMEMBER {
                if let Some(old) = self.recent.pop_front() {
                    self.seen.remove(&old);
                }
            }
            self.hub.publish(self.projection.redact(e));
        }
    }

    /// Publishes what may have been missed since the horizon, then moves the horizon up. Called
    /// right after LISTEN succeeds, so anything committing from now on is announced.
    async fn catch_up(&mut self) {
        let next = match horizon(&self.pool).await {
            Ok(h) => h,
            Err(error) => {
                warn!(%error, "fan-out: reading the horizon failed");
                return;
            }
        };
        if let Some(from) = self.horizon.clone() {
            let mut cursor: Option<(String, String)> = None;
            loop {
                match rows_since(&self.pool, &from, cursor.as_ref()).await {
                    Ok(rows) => {
                        let n = rows.len();
                        if let Some((xid, e)) = rows.last() {
                            cursor = Some((xid.clone(), e.id.to_string()));
                        }
                        self.publish(rows.into_iter().map(|(_, e)| e).collect());
                        if i64::try_from(n).unwrap_or(BATCH) < BATCH {
                            break;
                        }
                    }
                    Err(error) => {
                        // Keep the old horizon: the next catch-up retries the whole gap.
                        warn!(%error, "fan-out catch-up failed");
                        return;
                    }
                }
            }
        }
        self.horizon = Some(next);
    }

    /// While connected, the horizon may advance: whatever finished below it was announced.
    async fn advance(&mut self) {
        match horizon(&self.pool).await {
            Ok(h) => self.horizon = Some(h),
            Err(error) => debug!(%error, "fan-out: horizon tick failed"),
        }
    }
}

/// Runs until cancelled, reconnecting with backoff.
pub(crate) async fn run(
    pool: PgPool,
    hub: Hub,
    projection: PublicProjection,
    cancel: CancellationToken,
) {
    let mut f = Fanout {
        pool,
        hub,
        projection,
        horizon: None,
        recent: VecDeque::new(),
        seen: HashSet::new(),
    };
    let mut backoff = Duration::from_millis(250);
    loop {
        if cancel.is_cancelled() {
            return;
        }
        let mut listener = match PgListener::connect_with(&f.pool).await {
            Ok(l) => l,
            Err(error) => {
                warn!(%error, "fan-out: cannot open the LISTEN connection; retrying");
                tokio::select! {
                    () = tokio::time::sleep(backoff) => {},
                    () = cancel.cancelled() => return,
                }
                backoff = (backoff * 2).min(Duration::from_secs(10));
                continue;
            }
        };
        if let Err(error) = listener.listen(CHANNEL).await {
            warn!(%error, "fan-out: LISTEN failed; retrying");
            continue;
        }
        backoff = Duration::from_millis(250);
        // Anything committed while we were not listening.
        f.catch_up().await;
        debug!("fan-out listening on {CHANNEL}");
        let mut tick = tokio::time::interval(HORIZON_TICK);
        tick.tick().await;
        loop {
            let first = tokio::select! {
                n = listener.try_recv() => n,
                _ = tick.tick() => {
                    f.advance().await;
                    continue;
                }
                () = cancel.cancelled() => return,
            };
            let mut ids = match first {
                Ok(Some(n)) => vec![n.payload().to_owned()],
                // The connection dropped and sqlx reconnected: notifications may be lost.
                Ok(None) => {
                    f.catch_up().await;
                    continue;
                }
                Err(error) => {
                    warn!(%error, "fan-out: listen connection failed; reconnecting");
                    break;
                }
            };
            // Gather the rest of a burst into one read.
            let deadline = tokio::time::Instant::now() + BATCH_WINDOW;
            while ids.len() < 256 {
                match tokio::time::timeout_at(deadline, listener.try_recv()).await {
                    Ok(Ok(Some(n))) => ids.push(n.payload().to_owned()),
                    _ => break,
                }
            }
            match rows_by_id(&f.pool, &ids).await {
                Ok(events) => f.publish(events),
                Err(error) => warn!(%error, "fan-out: reading announced rows failed"),
            }
        }
    }
}
