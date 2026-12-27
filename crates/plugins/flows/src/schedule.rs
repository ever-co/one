//! The `schedule` trigger (spec 082, plan §7.2): the job `flows.schedule_due`, enqueued every
//! minute, fires each schedule trigger that is due.
//!
//! A schedule trigger's row keeps its `cron`, its `timezone` (none: UTC) and `next_fire_at`, the
//! next time it fires: the save sets it, and keeps it while the trigger's schedule is unchanged.
//! When it fires is the schedule contract's (`ever_one_schedule_api`): a fixed time fires once on
//! each day it names, also on a day the clock skips or repeats it; an interval follows real time.
//!
//! A pass takes the due rows one at a time, each in its own transaction, claimed in the database
//! (`FOR UPDATE SKIP LOCKED`): another worker passes over a row taken, and finds it no longer due
//! once its transaction commits. It goes on until no row is due (it took
//! 200 at most, a budget one workspace's schedules could fill for every tenant), in turns: within
//! a turn a workspace fires at most [`SHARE`] rows while another workspace has one due, so one
//! workspace's hundreds never hold another's back. A pass stops after [`PASS_BUDGET`] of work, by
//! the process's own timer (the worker runs one job at a time, and takes a job claimed over five
//! minutes ago again): what it leaves is the next pass's, a minute later, and a time left behind
//! that way is counted `missed`. For each row:
//!
//! - the time it runs for is the latest it fired at or before now: after downtime, one run, for
//!   the latest time; the earlier ones since `next_fire_at` are counted in its `missed` field (at
//!   most [`MISSED_COUNTED`]) and never run;
//! - `next_fire_at` moves to the first time after now;
//! - [`runs::start_triggered`] starts the run, keyed `cron:<trigger>:<the time in RFC 3339 UTC>`,
//!   so one time runs once even when a row is read twice (a clock set back, a save in between).
//!
//! A clock set back fires nothing until it passes `next_fire_at` again; when a schedule fires reads
//! no clock but the engine's (only the length of a pass is the process's timer's).

use std::collections::HashMap;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use ever_one_core::{OneError, WorkspaceId};
use ever_one_flow_api::{Document, Problem};
use ever_one_plugin_api::{JobHandler, JobOutcome, Schedule};
use ever_one_schedule_api::{Cron, CronError, Zone, key};
use serde_json::{Map, Value, json};
use sqlx::{PgConnection, Row};
use time::OffsetDateTime;

use crate::Deps;
use crate::kinds::SCHEDULE;
use crate::runs::{self, Fire, Launched};
use crate::store::{pg, ts};

/// The job.
pub(crate) const DUE: &str = "flows.schedule_due";

/// How many rows of one workspace a pass fires in a turn while another workspace has one due.
pub(crate) const SHARE: usize = 20;

/// How long a pass works at most; what it leaves is the next pass's.
pub(crate) const PASS_BUDGET: Duration = Duration::from_secs(30);

/// How many missed times a run counts at most.
pub(crate) const MISSED_COUNTED: usize = 1000;

/// The job, every minute.
pub(crate) fn schedules() -> Vec<Schedule> {
    vec![Schedule {
        kind: DUE,
        every: Duration::from_secs(60),
        payload: json!({}),
    }]
}

/// `flows.schedule_due`.
pub(crate) struct Due(pub(crate) Deps);

#[async_trait]
impl JobHandler for Due {
    fn kind(&self) -> &'static str {
        DUE
    }

    async fn run(&self, _payload: Value) -> JobOutcome {
        match due(&self.0).await {
            Ok(_) => JobOutcome::Done,
            Err(error) => error.into(),
        }
    }
}

/// The schedule of a trigger: its expression and its zone (UTC when it names none).
///
/// # Errors
/// What the schedule contract refuses, naming the field and the part.
pub(crate) fn parse(cron: &str, timezone: Option<&str>) -> Result<(Cron, Zone), CronError> {
    let zone = timezone.map_or(Ok(Zone::UTC), Zone::parse)?;
    Ok((Cron::parse(cron)?, zone))
}

/// A schedule trigger's `(cron, timezone)` from its filter.
pub(crate) fn of_filter(filter: &Map<String, Value>) -> Option<(String, Option<String>)> {
    let cron = filter.get("cron").and_then(Value::as_str)?;
    let zone = filter.get("timezone").and_then(Value::as_str);
    Some((cron.to_owned(), zone.map(str::to_owned)))
}

/// What a document's schedule triggers have that the grammar or the zone database does not: at
/// save, never accepted and ignored (`trigger.filter`, at the field).
pub(crate) fn problems(document: &Document) -> Vec<Problem> {
    let mut out = Vec::new();
    for (i, trigger) in document.triggers.iter().enumerate() {
        if trigger.kind != SCHEDULE.id {
            continue;
        }
        if let Some(Err(e)) = trigger
            .filter
            .get("cron")
            .and_then(Value::as_str)
            .map(Cron::parse)
        {
            out.push(Problem::new(
                "trigger.filter",
                format!("/triggers/{i}/filter/cron"),
                format!("the schedule's {e}"),
            ));
        }
        if let Some(Err(e)) = trigger
            .filter
            .get("timezone")
            .and_then(Value::as_str)
            .map(Zone::parse)
        {
            out.push(Problem::new(
                "trigger.filter",
                format!("/triggers/{i}/filter/timezone"),
                format!("the schedule's {e}"),
            ));
        }
    }
    out
}

/// The first time a schedule fires after `now`; `None` when it does not (within five years) or
/// does not read.
pub(crate) fn first_after(
    cron: &str,
    timezone: Option<&str>,
    now: OffsetDateTime,
) -> Option<OffsetDateTime> {
    let (cron, zone) = parse(cron, timezone).ok()?;
    cron.next_after(now, zone)
}

/// One pass, as the job runs it: [`due_within`] [`PASS_BUDGET`].
///
/// # Errors
/// Storage failures: the job is tried again, and a time already run finds its run.
pub(crate) async fn due(deps: &Deps) -> Result<Vec<Launched>, OneError> {
    due_within(deps, PASS_BUDGET).await
}

/// One pass: fires every due schedule trigger, in turns of at most [`SHARE`] rows a workspace
/// while another workspace has one due, until none is due or `budget` is spent (one row at
/// least); answers what came of each, in order.
///
/// # Errors
/// Storage failures: the job is tried again, and a time already run finds its run.
pub(crate) async fn due_within(deps: &Deps, budget: Duration) -> Result<Vec<Launched>, OneError> {
    let began = Instant::now();
    let mut out = Vec::new();
    // The rows each workspace fired in this turn.
    let mut turn: HashMap<String, usize> = HashMap::new();
    loop {
        let served: Vec<String> = turn
            .iter()
            .filter(|(_, fired)| **fired >= SHARE)
            .map(|(workspace, _)| workspace.clone())
            .collect();
        let now = deps.starter.now();
        let mut tx = deps.pool.begin().await.map_err(pg)?;
        if let Some((workspace, fired)) = fire_next(deps, &mut tx, now, &served).await? {
            tx.commit().await.map_err(pg)?;
            *turn.entry(workspace).or_default() += 1;
            out.push(fired);
        } else {
            tx.rollback().await.map_err(pg)?;
            if served.is_empty() {
                break;
            }
            // Only workspaces that had their share have rows due: the next turn.
            turn.clear();
        }
        if began.elapsed() >= budget {
            break;
        }
    }
    Ok(out)
}

/// Claims one due row of a workspace not in `served` (another worker's is passed over) and fires
/// it, in `tx`; answers its workspace and what came of it.
async fn fire_next(
    deps: &Deps,
    tx: &mut PgConnection,
    now: OffsetDateTime,
    served: &[String],
) -> Result<Option<(String, Launched)>, OneError> {
    let Some(row) = sqlx::query(
        "SELECT t.workflow_id, t.idx, t.workspace_id, t.cron, t.timezone, t.next_fire_at
           FROM p_flows.triggers t JOIN p_flows.workflows w ON w.id = t.workflow_id
          WHERE t.cron IS NOT NULL AND t.next_fire_at <= $1 AND w.deleted_at IS NULL
            AND NOT (t.workspace_id = ANY($2))
          ORDER BY t.next_fire_at
          LIMIT 1
            FOR UPDATE OF t SKIP LOCKED",
    )
    .bind(now)
    .bind(served)
    .fetch_optional(&mut *tx)
    .await
    .map_err(pg)?
    else {
        return Ok(None);
    };
    let workflow: String = row.try_get("workflow_id").map_err(pg)?;
    let idx: i32 = row.try_get("idx").map_err(pg)?;
    let workspace_id: String = row.try_get("workspace_id").map_err(pg)?;
    let cron: String = row.try_get("cron").map_err(pg)?;
    let timezone: Option<String> = row.try_get("timezone").map_err(pg)?;
    let next: OffsetDateTime = row.try_get("next_fire_at").map_err(pg)?;
    let (Ok(workspace), Ok((cron, zone))) = (
        workspace_id.parse::<WorkspaceId>(),
        parse(&cron, timezone.as_deref()),
    ) else {
        // Saved valid, read no longer (a zone the database dropped): it stops, and says so once.
        tracing::warn!(%workflow, idx, "flows: a schedule that no longer reads stops");
        set_next(tx, &workflow, idx, None).await?;
        let stopped = Launched::Ignored("the schedule no longer reads".into());
        return Ok(Some((workspace_id, stopped)));
    };
    // The latest time at or before now runs; the earlier ones since `next_fire_at` are counted.
    let at = cron
        .last_at_or_before(now, zone)
        .filter(|at| *at >= next)
        .unwrap_or(next);
    let second = time::Duration::SECOND;
    let missed = cron
        .occurrences(next - second, at - second, zone, MISSED_COUNTED)
        .len();
    set_next(tx, &workflow, idx, cron.next_after(now, zone)).await?;
    let mut fields = Map::new();
    fields.insert("scheduled_at".into(), json!(ts(Some(at))));
    fields.insert("missed".into(), json!(missed));
    runs::start_triggered(
        deps,
        tx,
        Fire {
            workspace,
            workflow,
            trigger: idx,
            kind: SCHEDULE.id,
            fields,
            dedupe: key(&format!("cron:{idx}"), at),
            dedupe_by_place: None,
            bucket: String::new(),
            skip: None,
            refuse: None,
            now,
        },
    )
    .await
    .map(|launched| Some((workspace_id, launched)))
}

async fn set_next(
    tx: &mut PgConnection,
    workflow: &str,
    idx: i32,
    next: Option<OffsetDateTime>,
) -> Result<(), OneError> {
    sqlx::query("UPDATE p_flows.triggers SET next_fire_at = $3 WHERE workflow_id = $1 AND idx = $2")
        .bind(workflow)
        .bind(idx)
        .bind(next)
        .execute(&mut *tx)
        .await
        .map(|_| ())
        .map_err(pg)
}

#[cfg(test)]
mod tests {
    use ever_one_flow_api::Document;
    use serde_json::json;

    fn document(filter: &serde_json::Value) -> Document {
        serde_json::from_value(json!({
            "schema": "ever-flow/v1", "name": "Nightly",
            "triggers": [{ "kind": "manual" }, { "kind": "schedule", "filter": filter }],
            "steps": {}
        }))
        .unwrap()
    }

    #[test]
    fn a_schedule_the_grammar_or_the_zones_do_not_have_is_a_problem_at_its_field() {
        let problems = super::problems(&document(
            &json!({ "cron": "0 0 L * *", "timezone": "Mars/Olympus_Mons" }),
        ));
        let found: Vec<(&str, &str)> = problems
            .iter()
            .map(|p| (p.code.as_str(), p.path.as_str()))
            .collect();
        assert_eq!(
            found,
            [
                ("trigger.filter", "/triggers/1/filter/cron"),
                ("trigger.filter", "/triggers/1/filter/timezone"),
            ]
        );
        assert!(
            problems[0].message.contains("day of month: `L`"),
            "{problems:?}"
        );
        assert!(problems[1].message.contains("timezone"), "{problems:?}");
        // A schedule it reads, with or without a zone, has none.
        for filter in [
            json!({ "cron": "30 2 * * *" }),
            json!({ "cron": "*/15 * * * *", "timezone": "Europe/Berlin" }),
        ] {
            assert!(super::problems(&document(&filter)).is_empty(), "{filter}");
        }
    }

    #[test]
    fn no_zone_is_utc() {
        let now = time::macros::datetime!(2026-11-09 00:00 UTC);
        assert_eq!(
            super::first_after("30 2 * * *", None, now),
            Some(time::macros::datetime!(2026-11-09 02:30 UTC))
        );
        assert_eq!(
            super::first_after("0 9 * * *", Some("America/New_York"), now),
            Some(time::macros::datetime!(2026-11-09 14:00 UTC))
        );
        assert_eq!(
            super::first_after("0 9 * * *", Some("Nowhere/Here"), now),
            None
        );
    }
}
