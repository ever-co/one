//! Noise control (spec 038 / H17 decisions 21 and 23): what a channel remembers per dedupe key
//! (`p_notifications.throttle`), and whether the next notice of that key goes.
//!
//! - **Repeats** (decision 21): the first occurrence goes at once. A repeat of the state last sent
//!   within the repeat interval (24 h, 4 h for a firing alert, or the rule's own) is counted and
//!   held. A resolution goes once; an open condition after it goes at once (a new incident). An
//!   acknowledged condition is not repeated until it is resolved.
//! - **Flapping** (decision 23): the fifth change between a condition and its resolution within 30
//!   minutes goes, and then the key is silent until it has not changed for 15 minutes. When it
//!   settles, the state it settled in goes if it is not the one last sent (`notify.settle`).
//!
//! The clock is the event's time, so a backlog read late keeps the spacing its events had.
//! Notices that open or resolve nothing and have no dedupe fields (`member.joined`) are not
//! repeats of one another and skip all of this. Grouping (decision 22) is `pace::decide`'s.

use std::collections::HashMap;
use std::time::Duration;

use ever_one_core::{JobSpec, OneError};
use ever_one_notify_api::NoticeState;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::Row as _;
use time::OffsetDateTime;

use crate::{PgConnection, upstream};

/// The job that reports a flapping key's settled state.
pub(crate) const SETTLE_JOB: &str = "notify.settle";

/// Decision 21: how long a repeat is held unless a rule says otherwise.
pub(crate) const REPEAT: Duration = Duration::from_hours(24);

/// Decision 21: a firing alert's repeat interval.
pub(crate) const REPEAT_FIRING: Duration = Duration::from_hours(4);

/// Decision 23: the window in which changes are counted.
const FLAP_WINDOW: Duration = Duration::from_mins(30);

/// Decision 23: the changes within [`FLAP_WINDOW`] that make a key flap (the fifth starts it).
const FLAP_CHANGES: usize = 4;

/// Decision 23: how long a flapping key must not change before it is reported again.
pub(crate) const STABLE: Duration = Duration::from_mins(15);

/// Why a held notice was held (the delivery log's `suppressed_reason`).
pub(crate) const REPEATED: &str = "a repeat within the repeat interval";
/// The same, for an acknowledged condition.
pub(crate) const ACKNOWLEDGED: &str = "the condition is acknowledged";
/// The same, for a resolution already sent.
pub(crate) const RESOLVED: &str = "the resolution was already sent";
/// The same, while the key flaps. `notify.settle` sends such a delivery when the key settles in
/// a state other than the one last sent.
pub(crate) const FLAPPING: &str = "flapping: silent until stable for 15 minutes";

/// The repeat interval of `event_type` when no rule sets one.
pub(crate) fn default_repeat(event_type: &str) -> Duration {
    if event_type == "alert.firing" {
        REPEAT_FIRING
    } else {
        REPEAT
    }
}

/// One change of a key's state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Change {
    #[serde(with = "time::serde::rfc3339")]
    pub(crate) at: OffsetDateTime,
    pub(crate) state: String,
}

/// What a channel remembers of one dedupe key.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Memory {
    /// When a notice of the key last went.
    pub(crate) last_sent_at: Option<OffsetDateTime>,
    /// Its state (`open`, `resolved`, `none`).
    pub(crate) last_state: Option<String>,
    /// Notices held since.
    pub(crate) suppressed: i32,
    /// The changes within the flapping window; the last one is kept when older (it is the state
    /// the key is in).
    pub(crate) changes: Vec<Change>,
    /// Until when the key is silent.
    pub(crate) flapping_until: Option<OffsetDateTime>,
    /// Whether its open condition is acknowledged.
    pub(crate) acknowledged: bool,
}

/// Whether a notice goes, and when its key's flapping settles if this notice started or extended
/// it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Verdict {
    /// `None`: it goes. `Some(why)`: it is held.
    pub(crate) held: Option<&'static str>,
    /// When `notify.settle` should look at the key.
    pub(crate) settle_at: Option<OffsetDateTime>,
}

impl Memory {
    fn send(&mut self, state: NoticeState, at: OffsetDateTime) -> Option<&'static str> {
        self.last_sent_at = Some(at);
        self.last_state = Some(state.as_str().to_owned());
        self.suppressed = 0;
        if state != NoticeState::Open {
            self.acknowledged = false;
        }
        None
    }

    fn hold(&mut self, why: &'static str) -> &'static str {
        self.suppressed = self.suppressed.saturating_add(1);
        why
    }

    /// The state the key is in (its last change), when it opens or resolves something.
    pub(crate) fn seen_state(&self) -> Option<&str> {
        self.changes.last().map(|c| c.state.as_str())
    }

    /// Judges a notice of `state` at `at`, with `every` its repeat interval, and remembers it.
    pub(crate) fn judge(
        &mut self,
        state: NoticeState,
        at: OffsetDateTime,
        every: Duration,
    ) -> Verdict {
        let changed = state != NoticeState::None && self.seen_state() != Some(state.as_str());
        if changed {
            self.changes.push(Change {
                at,
                state: state.as_str().to_owned(),
            });
        }
        let floor = at - FLAP_WINDOW;
        let last = self.changes.last().cloned();
        self.changes.retain(|c| c.at > floor);
        if self.changes.is_empty() {
            self.changes.extend(last);
        }
        if let Some(until) = self.flapping_until {
            if at < until {
                let settle_at = changed.then(|| at + STABLE);
                if let Some(next) = settle_at {
                    self.flapping_until = Some(next);
                }
                return Verdict {
                    held: Some(self.hold(FLAPPING)),
                    settle_at,
                };
            }
            self.flapping_until = None;
        }
        if changed && self.changes.len() > FLAP_CHANGES {
            let until = at + STABLE;
            self.flapping_until = Some(until);
            return Verdict {
                held: self.send(state, at),
                settle_at: Some(until),
            };
        }
        let last_state = self.last_state.as_deref();
        let held = match state {
            NoticeState::Resolved if last_state == Some("resolved") => Some(self.hold(RESOLVED)),
            NoticeState::Open | NoticeState::None if last_state == Some(state.as_str()) => {
                if self.acknowledged && state == NoticeState::Open {
                    Some(self.hold(ACKNOWLEDGED))
                } else if self.last_sent_at.is_some_and(|sent| at - sent < every) {
                    Some(self.hold(REPEATED))
                } else {
                    self.send(state, at)
                }
            }
            _ => self.send(state, at),
        };
        Verdict {
            held,
            settle_at: None,
        }
    }

    /// Ends a flapping key's silence once it has been stable until `now`. `true`: the state it
    /// settled in is not the one last sent, and is now remembered as sent.
    pub(crate) fn settle(&mut self, now: OffsetDateTime) -> bool {
        if self.flapping_until.is_none_or(|until| until > now) {
            return false;
        }
        self.flapping_until = None;
        let last = self.changes.pop();
        self.changes.clear();
        self.changes.extend(last);
        let Some(seen) = self.seen_state().map(str::to_owned) else {
            return false;
        };
        if self.last_state.as_deref() == Some(seen.as_str()) {
            return false;
        }
        self.last_sent_at = Some(now);
        self.last_state = Some(seen);
        self.suppressed = 0;
        true
    }
}

/// Loads `channel`'s memory of `key`, held until `tx` ends. A key never seen has none.
async fn load(
    tx: &mut PgConnection,
    channel: &str,
    key: &str,
) -> Result<Option<(Memory, Option<String>)>, OneError> {
    let row = sqlx::query(
        "SELECT last_sent_at, last_state, suppressed, transitions, flapping_until,
                acknowledged_at IS NOT NULL AS acknowledged, seen_notice
           FROM p_notifications.throttle WHERE channel_id = $1 AND dedupe_key = $2
            FOR UPDATE",
    )
    .bind(channel)
    .bind(key)
    .fetch_optional(&mut *tx)
    .await
    .map_err(upstream)?;
    row.as_ref().map(remembered).transpose()
}

/// A throttle row as a memory and the notice it last saw.
fn remembered(row: &sqlx::postgres::PgRow) -> Result<(Memory, Option<String>), OneError> {
    let changes: Value = row.try_get("transitions").map_err(upstream)?;
    let memory = Memory {
        last_sent_at: Some(row.try_get("last_sent_at").map_err(upstream)?),
        last_state: row.try_get("last_state").map_err(upstream)?,
        suppressed: row.try_get("suppressed").map_err(upstream)?,
        changes: serde_json::from_value(changes).unwrap_or_default(),
        flapping_until: row.try_get("flapping_until").map_err(upstream)?,
        acknowledged: row.try_get("acknowledged").map_err(upstream)?,
    };
    Ok((memory, row.try_get("seen_notice").map_err(upstream)?))
}

/// Writes `channel`'s memory of `key`.
async fn store(
    tx: &mut PgConnection,
    channel: &str,
    key: &str,
    memory: &Memory,
    seen: Option<&str>,
) -> Result<(), OneError> {
    let Some(sent) = memory.last_sent_at else {
        return Ok(());
    };
    sqlx::query(
        "INSERT INTO p_notifications.throttle
             (channel_id, dedupe_key, last_sent_at, last_state, suppressed, transitions,
              flapping_until, acknowledged_at, seen_notice)
         VALUES ($1, $2, $3, $4, $5, $6, $7, CASE WHEN $8 THEN now() END, $9)
         ON CONFLICT (channel_id, dedupe_key) DO UPDATE
            SET last_sent_at = EXCLUDED.last_sent_at, last_state = EXCLUDED.last_state,
                suppressed = EXCLUDED.suppressed, transitions = EXCLUDED.transitions,
                flapping_until = EXCLUDED.flapping_until,
                acknowledged_at = CASE WHEN $8 THEN p_notifications.throttle.acknowledged_at END,
                seen_notice = EXCLUDED.seen_notice",
    )
    .bind(channel)
    .bind(key)
    .bind(sent)
    .bind(&memory.last_state)
    .bind(memory.suppressed)
    .bind(json!(memory.changes))
    .bind(memory.flapping_until)
    .bind(memory.acknowledged)
    .bind(seen)
    .execute(&mut *tx)
    .await
    .map_err(upstream)?;
    Ok(())
}

/// One key's memory on one channel, as a pass holds it.
#[derive(Debug, Default)]
struct Held {
    memory: Memory,
    seen: Option<String>,
    /// Changed since it was read: written when the pass flushes.
    dirty: bool,
}

/// The memories a router pass judges by: read together and locked (`FOR UPDATE`)
/// until the pass's transaction ends, changed in memory, and written together at
/// [`flush`](Self::flush). Whatever reads the throttle table itself in the pass (an
/// acknowledgement) flushes first.
#[derive(Debug, Default)]
pub(crate) struct Memories {
    held: HashMap<(String, String), Held>,
}

impl Memories {
    /// Reads (and locks) the memories of `pairs` (channel, key) in one statement; a pair without
    /// a row is remembered as new.
    ///
    /// # Errors
    /// When they cannot be read.
    pub(crate) async fn read(
        &mut self,
        tx: &mut PgConnection,
        pairs: Vec<(String, String)>,
    ) -> Result<(), OneError> {
        let pairs: Vec<(String, String)> = pairs
            .into_iter()
            .filter(|p| !self.held.contains_key(p))
            .collect();
        if pairs.is_empty() {
            return Ok(());
        }
        let (channels, keys): (Vec<String>, Vec<String>) = pairs.iter().cloned().unzip();
        let rows = sqlx::query(
            "SELECT channel_id, dedupe_key, last_sent_at, last_state, suppressed, transitions,
                    flapping_until, acknowledged_at IS NOT NULL AS acknowledged, seen_notice
               FROM p_notifications.throttle
              WHERE (channel_id, dedupe_key) IN (SELECT * FROM unnest($1::text[], $2::text[]))
              ORDER BY channel_id, dedupe_key
                FOR UPDATE",
        )
        .bind(&channels)
        .bind(&keys)
        .fetch_all(&mut *tx)
        .await
        .map_err(upstream)?;
        for row in &rows {
            let channel: String = row.try_get("channel_id").map_err(upstream)?;
            let key: String = row.try_get("dedupe_key").map_err(upstream)?;
            let (memory, seen) = remembered(row)?;
            self.held.insert(
                (channel, key),
                Held {
                    memory,
                    seen,
                    dirty: false,
                },
            );
        }
        for pair in pairs {
            self.held.entry(pair).or_default();
        }
        Ok(())
    }

    /// Judges notice `notice` (of `state`, at `at`) for `channel` under its key's memory, and
    /// queues `notify.settle` when it started or extended a flapping silence. A memory the pass
    /// has not read yet is read (and locked) first.
    ///
    /// # Errors
    /// When the memory cannot be read, or the settle job cannot be queued.
    #[allow(
        clippy::too_many_arguments,
        reason = "the notice's own facts, as the per-notice judge took them"
    )]
    pub(crate) async fn judge(
        &mut self,
        tx: &mut PgConnection,
        channel: &str,
        key: &str,
        notice: &str,
        state: NoticeState,
        at: OffsetDateTime,
        every: Duration,
    ) -> Result<Option<&'static str>, OneError> {
        let pair = (channel.to_owned(), key.to_owned());
        if !self.held.contains_key(&pair) {
            let (memory, seen) = load(tx, channel, key).await?.unwrap_or_default();
            self.held.insert(
                pair.clone(),
                Held {
                    memory,
                    seen,
                    dirty: false,
                },
            );
        }
        let Some(held) = self.held.get_mut(&pair) else {
            return Ok(None);
        };
        let verdict = held.memory.judge(state, at, every);
        if state != NoticeState::None {
            held.seen = Some(notice.to_owned());
        }
        held.dirty = true;
        if let Some(when) = verdict.settle_at {
            let job = JobSpec::at(SETTLE_JOB, json!({ "channel": channel, "key": key }), when);
            let once = format!("{SETTLE_JOB}:{channel}:{key}:{}", when.unix_timestamp());
            ever_one_db::enqueue_job_once(tx, &job, &once)
                .await
                .map_err(OneError::from)?;
        }
        Ok(verdict.held)
    }

    /// Whether `channel` was last sent `key` open, when this pass holds that memory.
    pub(crate) fn open_on(&self, channel: &str, key: &str) -> Option<bool> {
        self.held
            .get(&(channel.to_owned(), key.to_owned()))
            .map(|h| h.memory.last_state.as_deref() == Some("open"))
    }

    /// Forgets every memory of `key` (flushed first): an acknowledgement changed their rows.
    pub(crate) fn forget(&mut self, key: &str) {
        self.held.retain(|(_, k), _| k != key);
    }

    /// Writes the changed memories in one statement.
    ///
    /// # Errors
    /// When they cannot be written.
    pub(crate) async fn flush(&mut self, tx: &mut PgConnection) -> Result<(), OneError> {
        let mut rows = Rows::default();
        for ((channel, key), held) in &mut self.held {
            if !std::mem::take(&mut held.dirty) {
                continue;
            }
            // A key nothing was ever sent for has no row (as `store` leaves it).
            let Some(sent) = held.memory.last_sent_at else {
                continue;
            };
            rows.channel.push(channel.clone());
            rows.key.push(key.clone());
            rows.sent.push(sent);
            rows.state.push(held.memory.last_state.clone());
            rows.suppressed.push(held.memory.suppressed);
            rows.changes.push(json!(held.memory.changes));
            rows.flapping.push(held.memory.flapping_until);
            rows.acknowledged.push(held.memory.acknowledged);
            rows.seen.push(held.seen.clone());
        }
        if rows.channel.is_empty() {
            return Ok(());
        }
        sqlx::query(
            "INSERT INTO p_notifications.throttle
                 (channel_id, dedupe_key, last_sent_at, last_state, suppressed, transitions,
                  flapping_until, acknowledged_at, seen_notice)
             SELECT c, k, s, st, n, tr, f, CASE WHEN a THEN now() END, seen
               FROM unnest($1::text[], $2::text[], $3::timestamptz[], $4::text[], $5::int4[],
                           $6::jsonb[], $7::timestamptz[], $8::bool[], $9::text[])
                    AS u(c, k, s, st, n, tr, f, a, seen)
             ON CONFLICT (channel_id, dedupe_key) DO UPDATE
                SET last_sent_at = EXCLUDED.last_sent_at, last_state = EXCLUDED.last_state,
                    suppressed = EXCLUDED.suppressed, transitions = EXCLUDED.transitions,
                    flapping_until = EXCLUDED.flapping_until,
                    acknowledged_at = CASE WHEN EXCLUDED.acknowledged_at IS NOT NULL
                                           THEN p_notifications.throttle.acknowledged_at END,
                    seen_notice = EXCLUDED.seen_notice",
        )
        .bind(rows.channel)
        .bind(rows.key)
        .bind(rows.sent)
        .bind(rows.state)
        .bind(rows.suppressed)
        .bind(rows.changes)
        .bind(rows.flapping)
        .bind(rows.acknowledged)
        .bind(rows.seen)
        .execute(&mut *tx)
        .await
        .map_err(upstream)?;
        Ok(())
    }
}

/// The columns of the memories a flush writes.
#[derive(Default)]
struct Rows {
    channel: Vec<String>,
    key: Vec<String>,
    sent: Vec<OffsetDateTime>,
    state: Vec<Option<String>>,
    suppressed: Vec<i32>,
    changes: Vec<Value>,
    flapping: Vec<Option<OffsetDateTime>>,
    acknowledged: Vec<bool>,
    seen: Vec<Option<String>>,
}

/// Ends `channel`'s silence on `key` when it has been stable long enough. Returns the notice to
/// send when the key settled in a state other than the one last sent.
///
/// # Errors
/// When the memory cannot be read or written.
pub(crate) async fn settle(
    tx: &mut PgConnection,
    channel: &str,
    key: &str,
) -> Result<Option<String>, OneError> {
    let Some((mut memory, seen)) = load(tx, channel, key).await? else {
        return Ok(None);
    };
    let now = OffsetDateTime::now_utc();
    let report = memory.settle(now);
    store(tx, channel, key, &memory, seen.as_deref()).await?;
    Ok(report.then_some(seen).flatten())
}

/// Acknowledges the open condition of `key` on every channel that announced it: it is not repeated
/// until it is resolved.
///
/// # Errors
/// When the memory cannot be written.
pub(crate) async fn acknowledge(
    tx: &mut PgConnection,
    key: &str,
) -> Result<Vec<(String, Option<String>)>, OneError> {
    sqlx::query_as(
        "UPDATE p_notifications.throttle SET acknowledged_at = now()
          WHERE dedupe_key = $1 AND last_state = 'open' AND acknowledged_at IS NULL
          RETURNING channel_id, seen_notice",
    )
    .bind(key)
    .fetch_all(&mut *tx)
    .await
    .map_err(upstream)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, reason = "a test")]

    use std::time::Duration;

    use ever_one_notify_api::NoticeState::{None as Plain, Open, Resolved};
    use time::OffsetDateTime;

    use super::{ACKNOWLEDGED, FLAPPING, Memory, REPEAT, REPEATED, RESOLVED, STABLE};

    fn t0() -> OffsetDateTime {
        OffsetDateTime::from_unix_timestamp(1_800_000_000).unwrap()
    }

    fn hours(h: u64) -> Duration {
        Duration::from_hours(h)
    }

    fn mins(m: u64) -> Duration {
        Duration::from_mins(m)
    }

    /// Scenario 5: a backup failing six nights running sends the first night and once a day after
    /// (the 24-h interval), and its recovery once.
    #[test]
    fn a_repeat_waits_out_its_interval_and_a_resolution_goes_once() {
        let mut m = Memory::default();
        let mut sent = Vec::new();
        for night in 0..6 {
            let at = t0() + hours(24 * night);
            sent.push(m.judge(Open, at, REPEAT).held);
            // A retry an hour later the same night.
            assert_eq!(m.judge(Open, at + hours(1), REPEAT).held, Some(REPEATED));
        }
        assert!(sent.iter().all(Option::is_none), "{sent:?}");
        assert_eq!(m.suppressed, 1);
        let recovered = t0() + hours(24 * 6);
        assert_eq!(m.judge(Resolved, recovered, REPEAT).held, None);
        assert_eq!(
            m.judge(Resolved, recovered + mins(5), REPEAT).held,
            Some(RESOLVED)
        );
        // A new failure after the recovery is a new incident: it goes at once.
        assert_eq!(m.judge(Open, recovered + mins(40), REPEAT).held, None);
    }

    /// A shorter interval (a firing alert's 4 h, or a rule's) repeats sooner.
    #[test]
    fn the_interval_is_the_one_given() {
        let mut m = Memory::default();
        assert_eq!(m.judge(Open, t0(), hours(4)).held, None);
        assert_eq!(
            m.judge(Open, t0() + hours(3), hours(4)).held,
            Some(REPEATED)
        );
        assert_eq!(m.judge(Open, t0() + hours(4), hours(4)).held, None);
    }

    /// Plain notices with dedupe fields repeat the same way; out-of-order ones are repeats.
    #[test]
    fn plain_notices_repeat_too() {
        let mut m = Memory::default();
        assert_eq!(m.judge(Plain, t0(), REPEAT).held, None);
        assert_eq!(m.judge(Plain, t0() - hours(1), REPEAT).held, Some(REPEATED));
        assert!(m.changes.is_empty(), "plain notices change nothing");
    }

    /// An acknowledged condition is not repeated however long it lasts; its resolution goes and
    /// the next incident is not acknowledged.
    #[test]
    fn an_acknowledged_condition_is_not_repeated() {
        let mut m = Memory::default();
        assert_eq!(m.judge(Open, t0(), REPEAT).held, None);
        m.acknowledged = true;
        assert_eq!(
            m.judge(Open, t0() + hours(30), REPEAT).held,
            Some(ACKNOWLEDGED)
        );
        assert_eq!(m.judge(Resolved, t0() + hours(31), REPEAT).held, None);
        assert!(!m.acknowledged);
        assert_eq!(m.judge(Open, t0() + hours(32), REPEAT).held, None);
        assert_eq!(m.judge(Open, t0() + hours(57), REPEAT).held, None);
    }

    /// Decision 23: four changes go, the fifth within 30 minutes goes and starts the silence; each
    /// change meanwhile extends it; settled in a state other than the last sent, that state goes.
    #[test]
    fn a_flapping_key_goes_silent_until_stable() {
        let mut m = Memory::default();
        let states = [
            Open, Resolved, Open, Resolved, Open, Resolved, Open, Resolved,
        ];
        let verdicts: Vec<_> = (0_u64..)
            .zip(states)
            .map(|(n, s)| m.judge(s, t0() + mins(2 * n), REPEAT))
            .collect();
        let held: Vec<_> = verdicts.iter().map(|v| v.held).collect();
        assert_eq!(
            held,
            [
                None,
                None,
                None,
                None,
                None,
                Some(FLAPPING),
                Some(FLAPPING),
                Some(FLAPPING)
            ]
        );
        assert_eq!(verdicts[4].settle_at, Some(t0() + mins(8) + STABLE));
        let last_change = t0() + mins(14);
        assert_eq!(verdicts[7].settle_at, Some(last_change + STABLE));
        assert_eq!(m.flapping_until, Some(last_change + STABLE));
        // A repeat of the same state while silent is held and extends nothing.
        let repeat = m.judge(Resolved, last_change + mins(1), REPEAT);
        assert_eq!((repeat.held, repeat.settle_at), (Some(FLAPPING), None));
        // Not yet stable: nothing to settle.
        assert!(!m.settle(last_change + mins(10)));
        assert!(m.flapping_until.is_some());
        // Stable: the key settled resolved, and the last sent was open.
        assert!(m.settle(last_change + STABLE));
        assert_eq!(m.last_state.as_deref(), Some("resolved"));
        assert_eq!(m.flapping_until, None);
        assert_eq!(m.changes.len(), 1);
        // Settling again reports nothing; the next open is a new incident.
        assert!(!m.settle(last_change + STABLE + mins(1)));
        assert_eq!(m.judge(Open, last_change + hours(1), REPEAT).held, None);
    }

    /// Changes spread over more than 30 minutes are not flapping, and a settled key whose last
    /// sent state is the one it settled in reports nothing.
    #[test]
    fn slow_changes_do_not_flap() {
        let mut m = Memory::default();
        let states = [Open, Resolved, Open, Resolved, Open, Resolved];
        for (n, s) in (0_u64..).zip(states) {
            let v = m.judge(s, t0() + mins(10 * n), REPEAT);
            assert_eq!(v.held, None, "change {n}");
        }
        assert!(m.changes.len() <= 3, "{:?}", m.changes);
        assert!(!m.settle(t0() + hours(2)));
    }
}
