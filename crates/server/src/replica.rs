//! This process in `one_replica` (spec 056 decisions 27 and 28a): its build (version and commit),
//! its role, and, for each durable consumer whose wanted event types are a list, that list. A
//! process registers before it serves or works ([`start`]), beats every [`BEAT`], and deletes its
//! row when it stops; one silent for [`GONE_AFTER_SECS`] is gone.
//!
//! Decision 28a: a consumer's pass stops before an event it does not want when a live replica of
//! another build wants that type for a consumer of the same name ([`others_want`]). That build's
//! pass takes it, instead of this one moving the shared cursor past it for good. Replicas of one
//! build never hold each other up, whatever their settings, and a consumer without a list holds for
//! nothing. A hold lasts at most `ONE_CONSUMER_HOLD_MAX` ([`hold_max_from_env`]): past it the pass
//! moves on, records the event in `one_consumer_passed` ([`passed`]) and stops holding for that
//! type until another replica wants it ([`Replica::gave_up`]).

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use ever_one_plugin_api::EventConsumer;
use serde_json::{Map, Value, json};
use sqlx::{PgConnection, PgPool};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

/// How often a replica says it is alive (decision 27).
pub(crate) const BEAT: Duration = Duration::from_secs(10);
/// How long a silent replica still counts as alive (decision 27).
pub(crate) const GONE_AFTER_SECS: i64 = 30;
/// A row this long silent is deleted: a process that crashed never deletes its own.
const FORGOTTEN_AFTER_SECS: i64 = 24 * 3600;
/// How long `one_consumer_passed` keeps an event (decision 28a's bound): the metrics show the
/// count of these days, a gauge, since older rows go.
pub(crate) const PASSED_KEPT_DAYS: i32 = 30;
/// How long a pass holds before one event for another build, by default (decision 28a's bound).
pub(crate) const HOLD_MAX_DEFAULT: Duration = Duration::from_mins(15);

/// `ONE_CONSUMER_HOLD_MAX`: how long a consumer's pass holds before one event that another build
/// wants (decision 28a), in seconds. Default [`HOLD_MAX_DEFAULT`]; 0 holds for nothing.
///
/// # Errors
/// A value that is not a whole number of seconds.
pub(crate) fn hold_max_from_env() -> anyhow::Result<Duration> {
    hold_max_of(std::env::var("ONE_CONSUMER_HOLD_MAX").ok().as_deref())
}

/// [`hold_max_from_env`]'s reading of one value (unset: `None`), for the configuration's check.
///
/// # Errors
/// A value that is not a whole number of seconds.
pub(crate) fn hold_max_of(value: Option<&str>) -> anyhow::Result<Duration> {
    match value.map(str::trim) {
        None | Some("") => Ok(HOLD_MAX_DEFAULT),
        Some(secs) => secs.parse().map(Duration::from_secs).map_err(|_| {
            anyhow::anyhow!("ONE_CONSUMER_HOLD_MAX={secs}: a whole number of seconds (default 900)")
        }),
    }
}

/// Where a consumer's pass stands before an event that another build wants (decision 28a).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Hold {
    /// It stops there for the first time: the hold starts, and is logged.
    First,
    /// It stopped there on an earlier pass, less than the bound ago.
    Waiting,
    /// It has held there for the bound (the time given): it moves past the event.
    Over(Duration),
}

/// What live replicas of other builds want of one event type ([`others_want`]).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Wanted {
    /// Their builds, `version` or `version+commit`.
    pub(crate) builds: Vec<String>,
    /// The replicas themselves, by id.
    pub(crate) replicas: BTreeSet<String>,
}

/// This process as a replica of the installation.
#[derive(Debug)]
pub(crate) struct Replica {
    id: String,
    version: String,
    commit: String,
    /// Decision 28a's bound: how long a pass holds before one event.
    hold_max: Duration,
    /// The event each consumer's pass last stopped before, and since when: the stop is logged once,
    /// not on every pass while it lasts, and the bound runs from it.
    held: Mutex<HashMap<&'static str, (String, Instant)>>,
    /// Per consumer and event type, the replicas its pass held for until the bound passed: it holds
    /// no more for that type while they are the ones that want it.
    given_up: Mutex<HashMap<(&'static str, String), BTreeSet<String>>>,
}

impl Default for Replica {
    fn default() -> Self {
        Self::new()
    }
}

impl Replica {
    /// A replica of this build: its version, the commit its image was built from
    /// (`ONE_BUILD_COMMIT`, which the image sets; empty elsewhere), and the hold's bound
    /// (`ONE_CONSUMER_HOLD_MAX`, which the configuration has already checked).
    pub(crate) fn new() -> Self {
        Self::of_build(
            env!("CARGO_PKG_VERSION"),
            &std::env::var("ONE_BUILD_COMMIT").unwrap_or_default(),
        )
        .holding_at_most(hold_max_from_env().unwrap_or(HOLD_MAX_DEFAULT))
    }

    /// A replica that says it runs `version` built from `commit` (a test's other build on the same
    /// stream).
    pub(crate) fn of_build(version: &str, commit: &str) -> Self {
        Self {
            id: format!("rep_{}", ulid::Ulid::new().to_string().to_lowercase()),
            version: version.to_owned(),
            commit: commit.trim().to_owned(),
            hold_max: HOLD_MAX_DEFAULT,
            held: Mutex::new(HashMap::new()),
            given_up: Mutex::new(HashMap::new()),
        }
    }

    /// This replica, with its passes holding before one event for at most `bound`.
    #[must_use]
    pub(crate) fn holding_at_most(mut self, bound: Duration) -> Self {
        self.hold_max = bound;
        self
    }

    /// Its id, `rep_<ulid>`.
    pub(crate) fn id(&self) -> &str {
        &self.id
    }

    /// Writes this replica's row, or says it is still alive: its role and what its consumers want.
    ///
    /// # Errors
    /// The database's.
    pub(crate) async fn beat(
        &self,
        pool: &PgPool,
        role: &str,
        consumers: &[Arc<dyn EventConsumer>],
    ) -> anyhow::Result<()> {
        sqlx::query(
            "INSERT INTO one_replica (id, role, version, build_commit, host, consumes)
             VALUES ($1, $2, $3, $4, $5, $6)
             ON CONFLICT (id) DO UPDATE
                SET role = EXCLUDED.role, consumes = EXCLUDED.consumes, seen_at = now()",
        )
        .bind(&self.id)
        .bind(role)
        .bind(&self.version)
        .bind(&self.commit)
        .bind(std::env::var("HOSTNAME").unwrap_or_default())
        .bind(consumes(consumers))
        .execute(pool)
        .await?;
        Ok(())
    }

    /// Deletes this replica's row: it no longer serves nor works. A row left behind counts as gone
    /// after [`GONE_AFTER_SECS`] anyway.
    pub(crate) async fn leave(&self, pool: &PgPool) {
        if let Err(error) = sqlx::query("DELETE FROM one_replica WHERE id = $1")
            .bind(&self.id)
            .execute(pool)
            .await
        {
            tracing::warn!(
                replica = %self.id,
                %error,
                "this replica's row is left; it counts as gone after 30 s"
            );
        }
    }

    /// Where `consumer`'s pass stands before `event`, which another build wants: the bound runs
    /// from the first pass that stopped there.
    pub(crate) fn hold(&self, consumer: &'static str, event: &str) -> Hold {
        self.hold_at(consumer, event, Instant::now())
    }

    fn hold_at(&self, consumer: &'static str, event: &str, now: Instant) -> Hold {
        let mut held = self.held.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some((at, since)) = held.get(consumer)
            && at == event
        {
            let waited = now.saturating_duration_since(*since);
            return if waited >= self.hold_max {
                Hold::Over(waited)
            } else {
                Hold::Waiting
            };
        }
        held.insert(consumer, (event.to_owned(), now));
        if self.hold_max.is_zero() {
            Hold::Over(Duration::ZERO)
        } else {
            Hold::First
        }
    }

    /// `consumer`'s pass held before an event of `event_type` for the bound while `replicas`
    /// wanted it: it holds no more for that type while no other replica wants it.
    pub(crate) fn give_up(
        &self,
        consumer: &'static str,
        event_type: &str,
        replicas: &BTreeSet<String>,
    ) {
        self.given_up
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert((consumer, event_type.to_owned()), replicas.clone());
    }

    /// Whether `consumer`'s pass gave `event_type` up for every replica in `replicas` (a replica
    /// that started since, the new build's worker, say, is waited for again).
    pub(crate) fn gave_up(
        &self,
        consumer: &'static str,
        event_type: &str,
        replicas: &BTreeSet<String>,
    ) -> bool {
        self.given_up
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&(consumer, event_type.to_owned()))
            .is_some_and(|before| replicas.is_subset(before))
    }
}

/// What `consumers` want, for `one_replica.consumes`: each one that declares a list, by name.
fn consumes(consumers: &[Arc<dyn EventConsumer>]) -> Value {
    let mut map = Map::new();
    for consumer in consumers {
        if let Some(mut types) = consumer.declares() {
            types.sort();
            types.dedup();
            map.insert(consumer.name().to_owned(), json!(types));
        }
    }
    Value::Object(map)
}

/// Registers `replica` as `role` with what `consumers` want, then beats every [`BEAT`] until
/// `cancel` and deletes the row. The first beat is written before this returns, so before the
/// process serves or works: no event it writes is older than its row.
///
/// Every process records its consumers' lists, a `serve` that runs none too: decision 28 rolls
/// `serve` before `worker`, so an event of a new type can be written before any worker of the new
/// build runs, and the older workers must hold before it until one does.
///
/// # Errors
/// The first beat's.
pub(crate) async fn start(
    replica: Arc<Replica>,
    pool: PgPool,
    role: &'static str,
    consumers: Arc<Vec<Arc<dyn EventConsumer>>>,
    cancel: CancellationToken,
) -> anyhow::Result<JoinHandle<()>> {
    replica.beat(&pool, role, &consumers).await?;
    Ok(tokio::spawn(async move {
        loop {
            tokio::select! {
                () = tokio::time::sleep(BEAT) => {},
                () = cancel.cancelled() => break,
            }
            if let Err(error) = replica.beat(&pool, role, &consumers).await {
                tracing::warn!(replica = replica.id(), %error, "replica heartbeat not written");
            }
            if let Err(error) = forget_old(&pool).await {
                tracing::debug!(%error, "old replicas and passed events not deleted this time");
            }
        }
        replica.leave(&pool).await;
    }))
}

/// The beat's clean-up: replicas silent for [`FORGOTTEN_AFTER_SECS`], and the events of
/// `one_consumer_passed` older than [`PASSED_KEPT_DAYS`].
///
/// # Errors
/// The database's.
pub(crate) async fn forget_old(pool: &PgPool) -> anyhow::Result<()> {
    sqlx::query(
        "DELETE FROM one_replica WHERE seen_at < now() - make_interval(secs => $1::bigint)",
    )
    .bind(FORGOTTEN_AFTER_SECS)
    .execute(pool)
    .await?;
    sqlx::query(
        "DELETE FROM one_consumer_passed WHERE passed_at < now() - make_interval(days => $1)",
    )
    .bind(PASSED_KEPT_DAYS)
    .execute(pool)
    .await?;
    Ok(())
}

/// The event types that live replicas of another build than `me` want for `consumer`, each with
/// those builds (`version` or `version+commit`) and replicas. Read after a pass's events: a replica
/// registers before it writes an event, so a pass that reads the event sees the replica.
///
/// # Errors
/// The database's.
pub(crate) async fn others_want(
    conn: &mut PgConnection,
    me: &Replica,
    consumer: &str,
) -> anyhow::Result<BTreeMap<String, Wanted>> {
    let rows: Vec<(String, String, String, Value)> = sqlx::query_as(
        "SELECT id, version, build_commit, consumes -> $2::text FROM one_replica
          WHERE consumes -> $2::text IS NOT NULL
            AND (version, build_commit) IS DISTINCT FROM ($3::text, $4::text)
            AND seen_at > now() - make_interval(secs => $1::bigint)",
    )
    .bind(GONE_AFTER_SECS)
    .bind(consumer)
    .bind(&me.version)
    .bind(&me.commit)
    .fetch_all(&mut *conn)
    .await?;
    let mut wanted: BTreeMap<String, Wanted> = BTreeMap::new();
    for (id, version, commit, types) in rows {
        let build = if commit.is_empty() {
            version
        } else {
            format!("{version}+{commit}")
        };
        for event_type in types
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
        {
            let entry = wanted.entry(event_type.to_owned()).or_default();
            if !entry.builds.contains(&build) {
                entry.builds.push(build.clone());
            }
            entry.replicas.insert(id.clone());
        }
    }
    Ok(wanted)
}

/// Records that `consumer`'s pass moved past `event` although live replicas of `builds` wanted it
/// (decision 28a's bound): no consumer of that name handled it. `true` the first time.
///
/// # Errors
/// The database's.
pub(crate) async fn passed(
    conn: &mut PgConnection,
    consumer: &str,
    event: &str,
    event_type: &str,
    builds: &str,
) -> anyhow::Result<bool> {
    let done = sqlx::query(
        "INSERT INTO one_consumer_passed (consumer, event_id, event_type, builds)
         VALUES ($1, $2, $3, $4) ON CONFLICT (consumer, event_id) DO NOTHING",
    )
    .bind(consumer)
    .bind(event)
    .bind(event_type)
    .bind(builds)
    .execute(&mut *conn)
    .await?;
    Ok(done.rows_affected() == 1)
}

/// How many events each consumer's passes moved past unhandled after the bound ([`passed`]) in the
/// last [`PASSED_KEPT_DAYS`], for the metrics beside its lag.
///
/// # Errors
/// The database's.
pub(crate) async fn passed_counts(conn: &mut PgConnection) -> anyhow::Result<Vec<(String, i64)>> {
    Ok(sqlx::query_as::<_, (String, i64)>(
        "SELECT consumer, count(*) FROM one_consumer_passed
          WHERE passed_at >= now() - make_interval(days => $1)
          GROUP BY consumer ORDER BY consumer",
    )
    .bind(PASSED_KEPT_DAYS)
    .fetch_all(&mut *conn)
    .await?)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::time::{Duration, Instant};

    use super::{HOLD_MAX_DEFAULT, Hold, Replica, hold_max_of};

    /// A hold is logged when a pass first stops before an event, not again while it waits there,
    /// and again when it stops before another; each consumer on its own. Past the bound, measured
    /// from the first stop, the pass moves past the event.
    #[test]
    fn a_hold_starts_once_per_event_and_ends_at_the_bound() {
        let me = Replica::of_build("1.4.0", "").holding_at_most(Duration::from_secs(60));
        let t0 = Instant::now();
        let later = |secs| t0 + Duration::from_secs(secs);
        assert_eq!(me.hold_at("a", "e1", t0), Hold::First);
        assert_eq!(me.hold_at("a", "e1", later(59)), Hold::Waiting);
        assert_eq!(me.hold_at("b", "e1", later(10)), Hold::First);
        assert_eq!(
            me.hold_at("a", "e1", later(61)),
            Hold::Over(Duration::from_secs(61))
        );
        assert_eq!(me.hold_at("b", "e1", later(61)), Hold::Waiting);
        // Another event starts its own hold; back on the first, the hold starts again.
        assert_eq!(me.hold_at("a", "e2", later(62)), Hold::First);
        assert_eq!(me.hold_at("a", "e1", later(63)), Hold::First);
        // A bound of 0 holds for nothing.
        let none = Replica::of_build("1.4.0", "").holding_at_most(Duration::ZERO);
        assert_eq!(none.hold_at("a", "e1", t0), Hold::Over(Duration::ZERO));
    }

    /// Given up for some replicas, a type is not held for again until another replica wants it.
    #[test]
    fn a_type_given_up_is_held_for_again_when_another_replica_wants_it() {
        let me = Replica::of_build("1.4.0", "");
        let ids = |list: &[&str]| {
            list.iter()
                .map(|s| (*s).to_owned())
                .collect::<BTreeSet<_>>()
        };
        assert!(!me.gave_up("a", "t", &ids(&["r1"])));
        me.give_up("a", "t", &ids(&["r1", "r2"]));
        assert!(me.gave_up("a", "t", &ids(&["r1", "r2"])));
        assert!(me.gave_up("a", "t", &ids(&["r2"])), "one of them gone");
        assert!(
            !me.gave_up("a", "t", &ids(&["r1", "r3"])),
            "a replica that started since"
        );
        assert!(!me.gave_up("a", "u", &ids(&["r1"])), "another type");
        assert!(!me.gave_up("b", "t", &ids(&["r1"])), "another consumer");
    }

    /// `ONE_CONSUMER_HOLD_MAX`: whole seconds, 15 minutes unset.
    #[test]
    fn the_bound_is_whole_seconds() {
        assert_eq!(hold_max_of(None).unwrap(), HOLD_MAX_DEFAULT);
        assert_eq!(hold_max_of(Some(" ")).unwrap(), HOLD_MAX_DEFAULT);
        assert_eq!(hold_max_of(Some("5")).unwrap(), Duration::from_secs(5));
        assert_eq!(hold_max_of(Some("0")).unwrap(), Duration::ZERO);
        assert!(hold_max_of(Some("15m")).is_err());
        assert!(hold_max_of(Some("-1")).is_err());
    }
}
