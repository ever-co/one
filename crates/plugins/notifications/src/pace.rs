//! Pacing a channel (spec 038 / H17 decision 19): a token bucket per channel, refilled at the rate
//! of its kind's `limits()` (a send without a token waits for one; the wait is not an attempt),
//! and burst collapse: past the 20th delivery to a channel within a minute, deliveries are
//! `grouped`, and one message listing them (the kind's `render_digest`) goes when that minute
//! ends (`notify.burst`).
//!
//! Grouping (decision 22): a delivery whose notice shares its `group_key` with an earlier notice
//! delivered to the same channel, within a minute of it (the notices' times), is `grouped`, and
//! one message listing that window's deliveries goes when the window ends (`notify.group`). The
//! first of them went at once.
//!
//! Both are decided by [`decide`]: by the router for a pass's deliveries together, as it makes
//! them, so a grouped delivery costs no job; and by the deliver job for its one.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::time::Duration;

use ever_one_core::{JobSpec, OneError};
use ever_one_notify_api::RateLimit;
use serde_json::json;
use time::OffsetDateTime;

use crate::{PgConnection, upstream};

/// The burst summary job's kind.
pub(crate) const BURST_JOB: &str = "notify.burst";

/// The group message job's kind.
pub(crate) const GROUP_JOB: &str = "notify.group";

/// Deliveries to one channel within a minute before the rest are grouped.
pub(crate) const BURST: i64 = 20;

/// How long a burst's window lasts.
const WINDOW: Duration = Duration::from_mins(1);

/// Takes a token from `channel`'s bucket. `None`: taken; `Some(wait)`: none until `wait` has
/// passed. The bucket's row stays held until `tx` ends: the caller's short deciding transaction,
/// committed before the send.
///
/// # Errors
/// When the bucket cannot be read or written.
pub(crate) async fn take_token(
    tx: &mut PgConnection,
    channel: &str,
    limit: RateLimit,
) -> Result<Option<Duration>, OneError> {
    let cap = f64::from(limit.sends.max(1));
    let rate = cap / limit.per.as_secs_f64().max(0.001);
    // One statement in the common case: the row held, refilled for the time since it was
    // last touched, a token taken when there is one, and what there was before answered.
    let take = || {
        sqlx::query_scalar::<_, f64>(
            "WITH cur AS (
                 SELECT LEAST($2, tokens + GREATEST(EXTRACT(EPOCH FROM clock_timestamp()
                                                            - refreshed_at), 0)::float8 * $3)
                        AS available
                   FROM p_notifications.buckets WHERE channel_id = $1 FOR UPDATE
             )
             UPDATE p_notifications.buckets b
                SET tokens = CASE WHEN cur.available >= 1 THEN cur.available - 1
                                  ELSE cur.available END,
                    refreshed_at = clock_timestamp()
               FROM cur
              WHERE b.channel_id = $1
          RETURNING cur.available",
        )
        .bind(channel)
        .bind(cap)
        .bind(rate)
    };
    let mut available = take().fetch_optional(&mut *tx).await.map_err(upstream)?;
    if available.is_none() {
        // The channel's first send: a full bucket, less the token it takes now.
        let made = sqlx::query(
            "INSERT INTO p_notifications.buckets (channel_id, tokens, refreshed_at)
             VALUES ($1, $2 - 1, clock_timestamp())
             ON CONFLICT (channel_id) DO NOTHING",
        )
        .bind(channel)
        .bind(cap)
        .execute(&mut *tx)
        .await
        .map_err(upstream)?;
        if made.rows_affected() == 1 {
            return Ok(None);
        }
        // Another send made it meanwhile.
        available = take().fetch_optional(&mut *tx).await.map_err(upstream)?;
    }
    let available = available.unwrap_or(cap);
    let wait = (available < 1.0).then(|| Duration::from_secs_f64((1.0 - available) / rate));
    Ok(wait)
}

/// A delivery whose grouping is still to be decided: the router collects those a pass
/// makes and [`decide`]s them together; the deliver job decides its one.
#[derive(Debug, Clone)]
pub(crate) struct Pending {
    pub(crate) delivery: String,
    pub(crate) channel: String,
    pub(crate) group_key: String,
}

/// How long before its window ends a delivery may still join it and leave the window's message
/// to the job queued when it opened. One that joins later (a backlog routed late) is late: that
/// message may be going or gone, so the window gets another, at the end of the [`LATE`]-long slot
/// it joined in (one per window and slot, however many join in it). It also covers the gap
/// between this clock and the database's, which runs the jobs.
const LATE: Duration = Duration::from_secs(5);

/// The lock under which decisions on `channel`'s group `group_key` take turns, and its message
/// reads them (decision 22).
fn group_lock(channel: &str, group_key: &str) -> String {
    format!("{GROUP_JOB}:{channel}:{group_key}")
}

/// The lock under which `channel`'s burst decisions take turns, and its summary reads them.
fn burst_lock(channel: &str) -> String {
    format!("{BURST_JOB}:{channel}")
}

/// Takes the transaction locks named `keys`, in their order (a set's), so two takers never wait
/// on each other in a cycle.
async fn lock(tx: &mut PgConnection, keys: &BTreeSet<String>) -> Result<(), OneError> {
    if keys.is_empty() {
        return Ok(());
    }
    let keys: Vec<&str> = keys.iter().map(String::as_str).collect();
    sqlx::query(
        "SELECT pg_advisory_xact_lock(hashtextextended(k, 22)) FROM unnest($1::text[]) AS k",
    )
    .bind(&keys)
    .execute(&mut *tx)
    .await
    .map_err(upstream)?;
    Ok(())
}

/// Before a summary reads what it lists: waits for the decisions that may add to it (`group`:
/// its window's group key; `None`: the channel's burst) and holds them off until `tx` ends. A
/// delivery decided after that read is late for it, and queues a message of its own.
///
/// # Errors
/// When the lock cannot be taken.
pub(crate) async fn before_reading(
    tx: &mut PgConnection,
    channel: &str,
    group: Option<&str>,
) -> Result<(), OneError> {
    let key = group.map_or_else(|| burst_lock(channel), |key| group_lock(channel, key));
    lock(tx, &BTreeSet::from([key])).await
}

/// One delivery of a group (a channel and a group key) as [`decide`] reads it: its id, when its
/// notice happened, and the end of the window it is grouped in, if any.
#[derive(Debug, Clone)]
struct Sibling {
    id: String,
    at: OffsetDateTime,
    due: Option<OffsetDateTime>,
}

/// The window delivery `id` of `group` joins (decision 22), and whether it opens it: `None` when
/// no delivery of the group (but a suppressed one) has a notice within the minute before its
/// own (by time, then id). It joins the earliest window of those within a minute of its notice
/// that has not ended before its notice, else opens one ending a minute after its notice (on a
/// whole second, rounded up: a job's payload carries whole seconds). The window is written into
/// `group`, so the next delivery decided sees it.
fn window(group: &mut [Sibling], id: &str) -> Option<(OffsetDateTime, bool)> {
    let me = group.iter().position(|s| s.id == id)?;
    let at = group[me].at;
    let near = |s: &Sibling| s.id != id && s.at > at - WINDOW && s.at < at + WINDOW;
    if !group
        .iter()
        .any(|s| near(s) && (s.at, s.id.as_str()) < (at, id))
    {
        return None;
    }
    let open = group
        .iter()
        .filter(|s| near(s))
        .filter_map(|s| s.due)
        .filter(|due| *due >= at)
        .min();
    let due = open.unwrap_or_else(|| {
        let due = at + WINDOW;
        match due.replace_nanosecond(0) {
            Ok(whole) if whole != due => whole + Duration::from_secs(1),
            _ => due,
        }
    });
    group[me].due = Some(due);
    Some((due, open.is_none()))
}

/// A row of [`SIBLINGS`]: a delivery's id, channel, group key, notice time and window end.
type SiblingRow = (
    String,
    String,
    String,
    OffsetDateTime,
    Option<OffsetDateTime>,
);

/// The deliveries of the groups of `pending` (all but suppressed ones) whose notices happened
/// within a minute of any of theirs.
const SIBLINGS: &str = "
    WITH pairs AS (
        SELECT d.channel_id AS channel, n.group_key AS key,
               min(n.occurred_at) - interval '60 seconds' AS lo,
               max(n.occurred_at) + interval '60 seconds' AS hi
          FROM p_notifications.deliveries d
          JOIN p_notifications.notices n ON n.id = d.notice_id
         WHERE d.id = ANY($1)
         GROUP BY 1, 2)
    SELECT d.id, d.channel_id, n.group_key, n.occurred_at, d.group_due_at
      FROM pairs p
      JOIN p_notifications.deliveries d ON d.channel_id = p.channel AND d.status <> 'suppressed'
      JOIN p_notifications.notices n ON n.id = d.notice_id AND n.group_key = p.key
     WHERE n.occurred_at > p.lo AND n.occurred_at < p.hi";

/// Those of the deliveries `$1` that come after the `$2`th to their channel within the minute
/// before each was made (ordered by when each was made, then by id).
const CROWDED: &str = "
    SELECT me.id FROM p_notifications.deliveries me
     WHERE me.id = ANY($1)
       AND (SELECT count(*) FROM p_notifications.deliveries d
             WHERE d.channel_id = me.channel_id AND d.status <> 'suppressed'
               AND d.created_at > me.created_at - interval '60 seconds'
               AND (d.created_at, d.id) < (me.created_at, me.id)) >= $2";

/// Decides how `pending`, deliveries just made, go (in the order they were made) and returns the
/// ids of those that go alone, now (the caller queues them).
///
/// A delivery whose notice shares its group key with an earlier notice delivered to the same
/// channel, within a minute of it, joins that group's window (decision 22, [`window`]). A window
/// it opens has its message queued (once) for when it ends; one it joins already has, unless the
/// window ends within [`LATE`]: then the window gets another message (once a [`LATE`]-long slot). Of the rest, one past the
/// 20th delivery to its channel within the minute before it was made is grouped in a burst
/// (decision 19), whose summary is queued (once) for a minute after the minute it was grouped in.
/// A grouped delivery is marked `grouped`, with its window's end, and gets no job of its own.
///
/// The decisions on one group, or on one channel's bursts, take turns (transaction locks), and a
/// message takes the same lock before it reads what it lists ([`before_reading`]): a delivery
/// grouped before that read is in the message, and one decided after it is late and queues
/// another. Four statements for a router pass, whatever its size, two more when it has a
/// burst, and one per window it opens.
///
/// # Errors
/// When the deliveries cannot be read or written, or a job cannot be queued.
pub(crate) async fn decide(
    tx: &mut PgConnection,
    pending: &[Pending],
) -> Result<Vec<String>, OneError> {
    if pending.is_empty() {
        return Ok(Vec::new());
    }
    let pairs: BTreeSet<String> = pending
        .iter()
        .map(|p| group_lock(&p.channel, &p.group_key))
        .collect();
    lock(tx, &pairs).await?;
    let now = OffsetDateTime::now_utc();
    let ids: Vec<&str> = pending.iter().map(|p| p.delivery.as_str()).collect();
    let rows: Vec<SiblingRow> = sqlx::query_as(SIBLINGS)
        .bind(&ids)
        .fetch_all(&mut *tx)
        .await
        .map_err(upstream)?;
    let mut groups: BTreeMap<(String, String), Vec<Sibling>> = BTreeMap::new();
    let mut pair_of: HashMap<String, (String, String)> = HashMap::new();
    for (id, channel, key, at, due) in rows {
        pair_of.insert(id.clone(), (channel.clone(), key.clone()));
        groups
            .entry((channel, key))
            .or_default()
            .push(Sibling { id, at, due });
    }
    // What to write: each grouped delivery's window end (none for a burst), and the messages.
    let mut grouped: Vec<(&str, Option<OffsetDateTime>)> = Vec::new();
    let mut opened = BTreeSet::new();
    let mut late = BTreeSet::new();
    let mut rest: Vec<&Pending> = Vec::new();
    for p in pending {
        let decided = pair_of.get(&p.delivery).and_then(|pair| {
            let group = groups.get_mut(pair)?;
            window(group, &p.delivery).map(|(due, opens)| (pair, due, opens))
        });
        let Some(((channel, key), due, opens)) = decided else {
            rest.push(p);
            continue;
        };
        grouped.push((p.delivery.as_str(), Some(due)));
        if due <= now + LATE {
            late.insert((channel.clone(), key.clone(), due));
        } else if opens {
            opened.insert((channel.clone(), key.clone(), due));
        }
    }
    let crowded: BTreeSet<String> = if rest.is_empty() {
        BTreeSet::new()
    } else {
        let rest_ids: Vec<&str> = rest.iter().map(|p| p.delivery.as_str()).collect();
        sqlx::query_scalar(CROWDED)
            .bind(&rest_ids)
            .bind(BURST)
            .fetch_all(&mut *tx)
            .await
            .map_err(upstream)?
            .into_iter()
            .collect()
    };
    let (burst, alone): (Vec<&Pending>, Vec<&Pending>) = rest
        .into_iter()
        .partition(|p| crowded.contains(&p.delivery));
    let bursting: BTreeSet<&str> = burst.iter().map(|p| p.channel.as_str()).collect();
    if !bursting.is_empty() {
        lock(tx, &bursting.iter().map(|c| burst_lock(c)).collect()).await?;
    }
    grouped.extend(burst.iter().map(|p| (p.delivery.as_str(), None)));
    if !grouped.is_empty() {
        let (ids, dues): (Vec<&str>, Vec<Option<OffsetDateTime>>) = grouped.into_iter().unzip();
        sqlx::query(
            "UPDATE p_notifications.deliveries d SET status = 'grouped', group_due_at = g.due
               FROM unnest($1::text[], $2::timestamptz[]) AS g(id, due) WHERE d.id = g.id",
        )
        .bind(&ids)
        .bind(&dues)
        .execute(&mut *tx)
        .await
        .map_err(upstream)?;
    }
    send_later(tx, opened, late, bursting).await?;
    Ok(alone.into_iter().map(|p| p.delivery.clone()).collect())
}

/// A window, by channel, group key and end.
type Window = (String, String, OffsetDateTime);

/// Queues [`decide`]'s messages: each window it `opened` at its end (once); each window joined
/// `late` at the end of the [`LATE`]-long slot it was joined in (once a slot); and the summary of
/// each channel `bursting` (once a minute: the minute it is grouped in). The slot and the minute
/// are read after the locks: one whose message has read under the lock is over, so a delivery
/// grouped late still gets one, which runs after its slot or minute ends.
async fn send_later(
    tx: &mut PgConnection,
    opened: BTreeSet<Window>,
    late: BTreeSet<Window>,
    bursting: BTreeSet<&str>,
) -> Result<(), OneError> {
    for (channel, key, due) in opened {
        let payload = json!({ "channel": channel, "group_key": key, "due": due.unix_timestamp() });
        let once = format!("{GROUP_JOB}:{channel}:{key}:{}", due.unix_timestamp());
        ever_one_db::enqueue_job_once(tx, &JobSpec::at(GROUP_JOB, payload, due), &once)
            .await
            .map_err(OneError::from)?;
    }
    let now = OffsetDateTime::now_utc();
    let span = i64::try_from(LATE.as_secs()).unwrap_or(5);
    let slot = now.unix_timestamp().div_euclid(span);
    let slot_end = OffsetDateTime::from_unix_timestamp((slot + 1) * span).unwrap_or(now + LATE);
    for (channel, key, due) in late {
        let at = due.unix_timestamp();
        let payload = json!({ "channel": channel, "group_key": key, "due": at });
        let once = format!("{GROUP_JOB}:{channel}:{key}:{at}:late:{slot}");
        ever_one_db::enqueue_job_once(tx, &JobSpec::at(GROUP_JOB, payload, slot_end), &once)
            .await
            .map_err(OneError::from)?;
    }
    let minute = now.unix_timestamp() / 60;
    for channel in bursting {
        let job = JobSpec::at(BURST_JOB, json!({ "channel": channel }), now + WINDOW);
        ever_one_db::enqueue_job_once(tx, &job, &format!("{BURST_JOB}:{channel}:{minute}"))
            .await
            .map_err(OneError::from)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use time::OffsetDateTime;

    use super::{BURST, Sibling, WINDOW, window};

    #[test]
    fn a_burst_is_more_than_twenty_a_minute() {
        assert_eq!(BURST, 20);
        assert_eq!(WINDOW.as_secs(), 60);
    }

    fn at(secs: i64) -> OffsetDateTime {
        OffsetDateTime::from_unix_timestamp(1_800_000_000 + secs)
            .unwrap_or(OffsetDateTime::UNIX_EPOCH)
    }

    fn sibling(id: &str, secs: i64) -> Sibling {
        Sibling {
            id: id.to_owned(),
            at: at(secs),
            due: None,
        }
    }

    /// Decision 22 as the router decides a pass, one delivery after another: the first goes
    /// alone, the second opens a window a minute after its notice, the next within it joins it,
    /// and one after that window's end opens the next.
    #[test]
    fn a_window_opens_at_the_second_and_takes_the_next_until_it_ends() {
        let mut group = vec![
            sibling("a", 0),
            sibling("b", 6),
            sibling("c", 12),
            sibling("d", 70),
        ];
        assert_eq!(window(&mut group, "a"), None);
        assert_eq!(window(&mut group, "b"), Some((at(66), true)));
        assert_eq!(window(&mut group, "c"), Some((at(66), false)));
        assert_eq!(window(&mut group, "d"), Some((at(130), true)));
        assert_eq!(window(&mut group, "e"), None, "not of the group");
    }

    /// A notice routed before an earlier one: it is grouped (the earlier is a sibling within the
    /// minute before it), and the earlier one, decided after, has none before it and goes alone.
    #[test]
    fn the_earlier_notice_decides_by_time_not_by_arrival() {
        let mut group = vec![sibling("x", 10), sibling("y", 5)];
        assert_eq!(window(&mut group, "x"), Some((at(70), true)));
        assert_eq!(window(&mut group, "y"), None);
    }

    /// A window ends on a whole second, rounded up: a job's payload carries whole seconds.
    #[test]
    fn a_window_ends_on_a_whole_second() {
        let half = time::Duration::milliseconds(500);
        let mut group = vec![
            Sibling {
                id: "a".into(),
                at: at(0) + half,
                due: None,
            },
            Sibling {
                id: "b".into(),
                at: at(1) + half,
                due: None,
            },
        ];
        assert_eq!(window(&mut group, "b"), Some((at(62), true)));
    }
}
