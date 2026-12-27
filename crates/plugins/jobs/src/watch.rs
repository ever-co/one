//! `jobs.watch` (spec 040 / H19 decision 23): every minute, the occurrences each scheduled job
//! should have had against the runs its target reported.
//!
//! An occurrence is looked at once its starting deadline and two minutes more have passed
//! (`starting_deadline_s + 120 s`): a target that started it has reported it by then. One with no
//! run row gets one, keyed as the node's agent keys that attempt (`job:<environment>/<resource>/
//! <name>:<occurrence ms>:1`):
//!
//! - **`missed`** (reason `not_reported`) when the target the job's resource is placed on is
//!   reachable: its agent is linked now, or, for a target without an agent, its health is
//!   `healthy` or `degraded`. The job's `job.missed` goes out ([`crate::outcome`]).
//! - **`unknown`** when it is not, or has not told its health yet: its buffered reports, when they
//!   arrive, move that row on (a node's catch-up reports what ran and what it missed itself).
//!
//! The watch's `missed` is a guess a report may still correct: a report of that attempt that
//! arrives later (a node's buffer still sending when it was linked again) moves the row on, as
//! for `unknown` ([`crate::reports`]).
//!
//! A suspended or deleted job, and one with no schedule or whose resource is placed nowhere, is
//! not watched; nor is a server's built-in or host task, which One fires itself
//! ([`crate::server_tasks`], [`crate::host_tasks`]). Each job keeps how far the watch has looked
//! (`watched_until`; from the job's creation the first time). A pass looks at most 7 days back and
//! records at most 100 occurrences per job (the newest), as the agent's catch-up does. The pass
//! runs as of its occurrence (the worker's `occurrence` in the payload), so a late pass judges what
//! was due then.

use std::collections::{BTreeSet, HashMap};
use std::time::Duration;

use async_trait::async_trait;
use ever_one_core::{OneError, PendingEvent};
use ever_one_db::OutboxWriter;
use ever_one_deploy_api::workload_target::TargetHealth;
use ever_one_plugin_api::{CronSchedule, JobHandler, JobOutcome};
use ever_one_schedule_api::{Cron, Zone};
use serde_json::{Value, json};
use sqlx::{PgConnection, Row as _};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use crate::store::{self, pg};
use crate::{Deps, outcome};

/// The job kind (and the program's name in the plan).
pub(crate) const KIND: &str = "jobs.watch";
/// How long after an occurrence's starting deadline a report is still waited for.
const GRACE: Duration = Duration::from_secs(120);
/// Jobs read per page.
const PAGE: i64 = 1_000;
/// The most occurrences recorded per job per pass.
const MOST: usize = 100;
/// How far back a pass looks.
const BACK: Duration = Duration::from_hours(7 * 24);
/// The reason of a row the watch made: no report of the attempt arrived.
pub(crate) const NOT_REPORTED: &str = "not_reported";

/// The schedule: every minute, in UTC.
pub(crate) fn schedule() -> CronSchedule {
    CronSchedule::new(KIND, "* * * * *", json!({}))
}

/// What one pass did.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Watched {
    /// Jobs looked at.
    pub(crate) jobs: usize,
    /// Rows made `missed`.
    pub(crate) missed: usize,
    /// Rows made `unknown`.
    pub(crate) unknown: usize,
}

/// One scheduled job as the watch reads it.
struct Due {
    id: String,
    workspace: String,
    project: Option<String>,
    environment: Option<String>,
    resource: String,
    name: String,
    schedule: String,
    timezone: Option<String>,
    starting_deadline_s: i32,
    active_deadline_s: i32,
    process: Option<String>,
    command: Value,
    target: Option<String>,
    release: Option<String>,
    from: OffsetDateTime,
}

/// The occurrences of `cron` in `zone` after `from` and at or before `until`, at most [`BACK`]
/// back and the newest [`MOST`] of them.
pub(crate) fn expected(
    cron: &Cron,
    zone: Zone,
    from: OffsetDateTime,
    until: OffsetDateTime,
) -> Vec<OffsetDateTime> {
    let from = from.max(until - BACK);
    // A minute schedule fires 10,080 times a week: enough to see every one, then keep the newest.
    let all = cron.occurrences(from, until, zone, 7 * 24 * 60 + 1);
    let skip = all.len().saturating_sub(MOST);
    all.into_iter().skip(skip).collect()
}

/// The run key the node's agent gives the first attempt of `occurrence`.
pub(crate) fn run_key(
    environment: &str,
    resource: &str,
    name: &str,
    occurrence: OffsetDateTime,
) -> String {
    format!("job:{environment}/{resource}/{name}:{}:1", ms(occurrence))
}

fn ms(t: OffsetDateTime) -> i64 {
    i64::try_from(t.unix_timestamp_nanos() / 1_000_000).unwrap_or(i64::MAX)
}

/// One pass as of `now`.
///
/// # Errors
/// Storage failures.
pub(crate) async fn watch(deps: &Deps, now: OffsetDateTime) -> Result<Watched, OneError> {
    let mut watched = Watched::default();
    let mut reachable: HashMap<String, bool> = HashMap::new();
    let mut after = String::new();
    loop {
        let page = page(deps, &after).await?;
        let Some(last) = page.last() else {
            break;
        };
        after.clone_from(&last.id);
        let full = i64::try_from(page.len()).unwrap_or(i64::MAX) >= PAGE;
        for job in page {
            let Some(target) = job.target.clone() else {
                continue;
            };
            let up = if let Some(&up) = reachable.get(&target) {
                up
            } else {
                let up = is_reachable(deps, &target).await?;
                reachable.insert(target, up);
                up
            };
            let (missed, unknown) = look(deps, &job, now, up).await?;
            watched.jobs += 1;
            watched.missed += missed;
            watched.unknown += unknown;
        }
        if !full {
            break;
        }
    }
    Ok(watched)
}

/// Whether `target` is reachable: its agent's link when it has one, else its health.
async fn is_reachable(deps: &Deps, target: &str) -> Result<bool, OneError> {
    if let Some(link) = deps.directory.link(target).await? {
        return Ok(link.connected());
    }
    Ok(deps
        .directory
        .resolve(target)
        .await?
        .is_some_and(|t| matches!(t.health, TargetHealth::Healthy | TargetHealth::Degraded)))
}

async fn page(deps: &Deps, after: &str) -> Result<Vec<Due>, OneError> {
    let rows = sqlx::query(
        "SELECT id, workspace_id, project_id, environment_id, resource_id, name, schedule, timezone,
                starting_deadline_s, active_deadline_s, process, command, target_id, release_id,
                COALESCE(watched_until, created_at) AS since
           FROM p_jobs.jobs
          WHERE deleted_at IS NULL AND schedule IS NOT NULL AND NOT suspended AND id > $1
            AND scope NOT IN ('server-task', 'host-task')
          ORDER BY id LIMIT $2",
    )
    .bind(after)
    .bind(PAGE)
    .fetch_all(&deps.pool)
    .await
    .map_err(pg)?;
    rows.iter()
        .map(|r| {
            Ok(Due {
                id: r.try_get("id")?,
                workspace: r.try_get("workspace_id")?,
                project: r.try_get("project_id")?,
                environment: r.try_get("environment_id")?,
                resource: r.try_get("resource_id")?,
                name: r.try_get("name")?,
                schedule: r.try_get("schedule")?,
                timezone: r.try_get("timezone")?,
                starting_deadline_s: r.try_get("starting_deadline_s")?,
                active_deadline_s: r.try_get("active_deadline_s")?,
                process: r.try_get("process")?,
                command: r.try_get("command")?,
                target: r.try_get("target_id")?,
                release: r.try_get("release_id")?,
                from: r.try_get("since")?,
            })
        })
        .collect::<Result<_, sqlx::Error>>()
        .map_err(pg)
}

/// Looks at one job: `(missed, unknown)` rows made.
async fn look(
    deps: &Deps,
    job: &Due,
    now: OffsetDateTime,
    reachable: bool,
) -> Result<(usize, usize), OneError> {
    let wait = Duration::from_secs(u64::try_from(job.starting_deadline_s).unwrap_or(0)) + GRACE;
    let until = now - wait;
    if until <= job.from {
        return Ok((0, 0));
    }
    let zone = job.timezone.as_deref().map_or(Ok(Zone::UTC), Zone::parse);
    let (cron, zone) = match (Cron::parse(&job.schedule), zone) {
        (Ok(cron), Ok(zone)) => (cron, zone),
        (Err(e), _) | (_, Err(e)) => {
            // A release refuses both; a row that holds one anyway is passed over, once.
            tracing::warn!(job = %job.id, error = %e, "jobs.watch: a job's schedule does not parse");
            return advance(deps, job, until).await.map(|()| (0, 0));
        }
    };
    let due = expected(&cron, zone, job.from, until);
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    // Another pass that holds the job, or has moved it on since this page was read, has it.
    let held = sqlx::query(
        "SELECT 1 FROM p_jobs.jobs
          WHERE id = $1 AND COALESCE(watched_until, created_at) = $2
          FOR UPDATE SKIP LOCKED",
    )
    .bind(&job.id)
    .bind(job.from)
    .fetch_optional(&mut *tx)
    .await
    .map_err(pg)?;
    if held.is_none() {
        return Ok((0, 0));
    }
    let seen: BTreeSet<i64> = sqlx::query_scalar::<_, OffsetDateTime>(
        "SELECT occurrence FROM p_jobs.runs
          WHERE job_id = $1 AND occurrence > $2 AND occurrence <= $3",
    )
    .bind(&job.id)
    .bind(job.from)
    .bind(until)
    .fetch_all(&mut *tx)
    .await
    .map_err(pg)?
    .into_iter()
    .map(ms)
    .collect();
    let status = if reachable { "missed" } else { "unknown" };
    let topic = store::topic(
        job.workspace
            .parse()
            .map_err(|_| OneError::internal(format!("job {} has no workspace", job.id)))?,
    );
    let mut made = 0;
    for occurrence in due.into_iter().filter(|o| !seen.contains(&ms(*o))) {
        if let Some(run) = record(&mut tx, job, occurrence, status).await? {
            made += 1;
            let mut events = vec![PendingEvent::new(
                topic.clone(),
                "job.run.ended",
                store::event(&mut tx, &run).await?,
            )];
            events.extend(outcome::ended(&mut tx, &run).await?);
            for event in &events {
                OutboxWriter::append(&mut tx, event)
                    .await
                    .map_err(OneError::from)?;
            }
        }
    }
    set_watched(&mut tx, &job.id, until).await?;
    tx.commit().await.map_err(pg)?;
    Ok(if reachable { (made, 0) } else { (0, made) })
}

/// The run row of an occurrence nobody reported: its id when it was made.
async fn record(
    conn: &mut PgConnection,
    job: &Due,
    occurrence: OffsetDateTime,
    status: &str,
) -> Result<Option<String>, OneError> {
    let id = format!("jrn_{}", ulid::Ulid::new().to_string().to_lowercase());
    let key = run_key(
        job.environment.as_deref().unwrap_or_default(),
        &job.resource,
        &job.name,
        occurrence,
    );
    let error = if status == "missed" {
        "no report of this occurrence from its target after its starting deadline"
    } else {
        "its target is not reachable: what became of this occurrence is not known yet"
    };
    let made = sqlx::query(
        "INSERT INTO p_jobs.runs (id, job_id, workspace_id, project_id, environment_id,
             resource_id, kind, trigger, occurrence, attempt, run_key, process, command, status,
             reason, error, target_id, release_id, deadline_s, ended_at)
         VALUES ($1, $2, $3, $4, $5, $6, 'user', 'schedule', $7, 1, $8, $9, $10, $11, $16, $12,
             $13, $14, $15, CASE WHEN $11 = 'missed' THEN now() END)
         ON CONFLICT DO NOTHING",
    )
    .bind(&id)
    .bind(&job.id)
    .bind(&job.workspace)
    .bind(&job.project)
    .bind(&job.environment)
    .bind(&job.resource)
    .bind(occurrence)
    .bind(&key)
    .bind(&job.process)
    .bind(&job.command)
    .bind(status)
    .bind(error)
    .bind(&job.target)
    .bind(&job.release)
    .bind(job.active_deadline_s)
    .bind(NOT_REPORTED)
    .execute(&mut *conn)
    .await
    .map_err(pg)?;
    if made.rows_affected() == 0 {
        return Ok(None);
    }
    store::newest(conn, &job.id, &id, ms(occurrence), 1).await?;
    Ok(Some(id))
}

async fn set_watched(
    conn: &mut PgConnection,
    job: &str,
    until: OffsetDateTime,
) -> Result<(), OneError> {
    sqlx::query("UPDATE p_jobs.jobs SET watched_until = $2 WHERE id = $1")
        .bind(job)
        .bind(until)
        .execute(&mut *conn)
        .await
        .map_err(pg)?;
    Ok(())
}

async fn advance(deps: &Deps, job: &Due, until: OffsetDateTime) -> Result<(), OneError> {
    let mut conn = deps.pool.acquire().await.map_err(pg)?;
    set_watched(&mut conn, &job.id, until).await
}

/// The handler the worker runs each minute.
pub(crate) struct Watch(pub(crate) Deps);

#[async_trait]
impl JobHandler for Watch {
    fn kind(&self) -> &'static str {
        KIND
    }

    async fn run(&self, payload: Value) -> JobOutcome {
        let now = payload
            .get("occurrence")
            .and_then(Value::as_str)
            .and_then(|t| OffsetDateTime::parse(t, &Rfc3339).ok())
            .unwrap_or_else(OffsetDateTime::now_utc);
        match watch(&self.0, now).await {
            Ok(w) => {
                if w.missed + w.unknown > 0 {
                    tracing::info!(
                        jobs = w.jobs,
                        missed = w.missed,
                        unknown = w.unknown,
                        "jobs.watch"
                    );
                }
                JobOutcome::Done
            }
            Err(e) => e.into(),
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, reason = "tests")]

    use ever_one_schedule_api::{Cron, Zone};
    use time::macros::datetime;

    use super::{MOST, expected, run_key};

    #[test]
    fn the_occurrences_between_two_looks_are_the_due_ones_newest_kept() {
        let nightly = Cron::parse("0 2 * * *").unwrap();
        let due = expected(
            &nightly,
            Zone::UTC,
            datetime!(2027-01-01 02:00 UTC),
            datetime!(2027-01-03 02:00 UTC),
        );
        assert_eq!(
            due,
            [
                datetime!(2027-01-02 02:00 UTC),
                datetime!(2027-01-03 02:00 UTC)
            ],
            "after the last look, up to and with the horizon"
        );
        let minutely = Cron::parse("* * * * *").unwrap();
        let due = expected(
            &minutely,
            Zone::UTC,
            datetime!(2026-01-01 00:00 UTC),
            datetime!(2027-01-01 00:00 UTC),
        );
        assert_eq!(due.len(), MOST);
        assert_eq!(due.last(), Some(&datetime!(2027-01-01 00:00 UTC)));
    }

    #[test]
    fn a_zone_moves_the_occurrences() {
        let nightly = Cron::parse("0 2 * * *").unwrap();
        let berlin = Zone::parse("Europe/Berlin").unwrap();
        let due = expected(
            &nightly,
            berlin,
            datetime!(2027-01-01 00:00 UTC),
            datetime!(2027-01-02 00:00 UTC),
        );
        assert_eq!(due, [datetime!(2027-01-01 01:00 UTC)]);
    }

    #[test]
    fn its_run_key_is_the_agents_for_the_first_attempt() {
        assert_eq!(
            run_key("env_1", "res_1", "nightly", datetime!(2027-01-01 02:00 UTC)),
            "job:env_1/res_1/nightly:1798768800000:1"
        );
    }
}
