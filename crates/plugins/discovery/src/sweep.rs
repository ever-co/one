//! The plugin's two recurring jobs.
//!
//! - **`discovery.scan_due`** (spec 080 decision 13, H59, the platform's side): every minute,
//!   it first closes scans a dead process left `running` (older than [`ABANDONED_AFTER`]); then
//!   each place of a workspace that uses discovery is scanned when its last scan is older than
//!   the period (`scan_period_minutes`, default 15; 0 turns scheduled scans off; a source that asks
//!   for a longer period, such as a connected account's hour, gets the longer), unless a scan of
//!   it runs now. The places are the ones each source lists as online, plus the places scanned
//!   before that a source does not list (a source whose places cannot be listed yet still gets
//!   its scheduled scans; one that is offline records a failed scan once per period). A place
//!   whose last [`VANISHED_AFTER`] scheduled scans all answered "no such place" and that its
//!   source does not list is no longer scheduled, until it is listed again or scanned on demand.
//!   Due places are taken **oldest last scan first, across every workspace**, so a sweep that runs
//!   out of its budget leaves the freshest for the next minute, never the same tail. The scans are
//!   asked for by `schedule`: no rate window, the audit names the platform. A place being adopted
//!   is skipped at once (its claim never waits for the place) and stays due, so one adoption never
//!   holds back the scheduled scans of other places.
//! - **`discovery.retention`** (decision 29), daily: scans beyond the newest 30 of each place,
//!   item events older than 90 days, and items gone for 30 days that were never adopted.
//! - **`discovery.orphans`**, hourly: removes the `adopted`
//!   resources no adoption in force names, made more than [`ORPHAN_AFTER`] ago. An adoption makes
//!   its resource before it records itself; one cut short in between (its process stopped)
//!   leaves a resource that stands for nothing. The sweep asks the resource model for this
//!   plugin's resources only, decides per workspace, and removes each through the model as the
//!   platform ([`Principal::System`]), so the model writes its tombstone, event and audit row. One
//!   run removes at most [`MAX_REMOVALS_PER_WORKSPACE`] in a workspace and
//!   [`MAX_REMOVALS_PER_RUN`] in all: an adoptions table restored
//!   from an older backup would make every adopted resource look like an orphan, and a tombstone
//!   of a kind managed elsewhere cannot be restored by hand; a run that reaches a cap says so in
//!   the log, and the rest wait for the next run.
//!
//! A payload names one workspace with `{"workspace": "<id>"}`; one whose `workspace` is not a
//! workspace id is refused (parked), never taken as "every workspace".

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use async_trait::async_trait;
use ever_one_core::{OneError, Principal, WorkspaceId};
use ever_one_plugin_api::{JobHandler, JobOutcome, Schedule};
use ever_one_resources_api::slots::{OwnedBy, OwnedQuery};
use serde_json::{Value, json};
use sqlx::Row;
use time::OffsetDateTime;

use crate::Deps;
use crate::scan::{self, ABANDONED_AFTER, NOT_FOUND, Requester};
use crate::store::pg;

/// The scheduled scans' job kind.
pub(crate) const SCAN_DUE: &str = "discovery.scan_due";
/// The retention job's kind.
pub(crate) const RETENTION: &str = "discovery.retention";
/// The orphan sweep's job kind.
pub(crate) const ORPHANS: &str = "discovery.orphans";

/// An `adopted` resource younger than this is never swept: its adoption may still be recording
/// itself (an adoption gives up after its deadline, at most
/// [`crate::adopt::LONGEST_ADOPT_DEADLINE`], well under this).
pub(crate) const ORPHAN_AFTER: Duration = Duration::from_hours(1);

/// Scans kept per place.
pub(crate) const KEEP_SCANS: i64 = 30;
/// Days item events are kept.
pub(crate) const KEEP_EVENT_DAYS: i32 = 90;
/// Days a gone item that was never adopted is kept.
pub(crate) const KEEP_GONE_DAYS: i32 = 30;

/// Scheduled scans in a row that answered "no such place" after which an unlisted place is no
/// longer scheduled.
pub(crate) const VANISHED_AFTER: usize = 3;

/// A sweep starts no scan after this long, so one sweep ends before the next is due.
const SWEEP_BUDGET: Duration = Duration::from_secs(50);

/// The most `adopted` resources one orphan sweep removes in one workspace: as many as one
/// adoption can make.
pub(crate) const MAX_REMOVALS_PER_WORKSPACE: usize = crate::adopt::MAX_ITEMS;
/// The most `adopted` resources one orphan sweep removes in all.
pub(crate) const MAX_REMOVALS_PER_RUN: usize = 1_000;

/// The workspace a job's payload names (`{"workspace": "<id>"}`), or `None` for every workspace.
///
/// # Errors
/// A `workspace` that is not a workspace id: never read as "every workspace".
pub(crate) fn only_workspace(payload: &Value) -> Result<Option<WorkspaceId>, String> {
    match &payload["workspace"] {
        Value::Null => Ok(None),
        Value::String(w) => w
            .parse::<WorkspaceId>()
            .map(Some)
            .map_err(|_| format!("the payload's `workspace` ({w}) is not a workspace id")),
        other => Err(format!(
            "the payload's `workspace` ({other}) is not a workspace id"
        )),
    }
}

/// The recurring jobs.
pub(crate) fn schedules() -> Vec<Schedule> {
    vec![
        Schedule {
            kind: SCAN_DUE,
            every: Duration::from_mins(1),
            payload: json!({}),
        },
        Schedule {
            kind: RETENTION,
            every: Duration::from_hours(24),
            payload: json!({}),
        },
        Schedule {
            kind: ORPHANS,
            every: Duration::from_hours(1),
            payload: json!({}),
        },
    ]
}

/// `discovery.scan_due`. A payload `{"workspace": "<id>"}` sweeps one workspace only.
pub(crate) struct ScanDue(pub(crate) Deps);

#[async_trait]
impl JobHandler for ScanDue {
    fn kind(&self) -> &'static str {
        SCAN_DUE
    }

    fn max_attempts(&self) -> i32 {
        // The next minute's sweep does the same work.
        1
    }

    async fn run(&self, payload: Value) -> JobOutcome {
        let only = match only_workspace(&payload) {
            Ok(only) => only,
            Err(why) => return JobOutcome::Park(why),
        };
        match sweep(&self.0, only).await {
            Ok(_) => JobOutcome::Done,
            Err(e) => JobOutcome::from(e),
        }
    }
}

/// What the sweep knows of a place from its scans.
#[derive(Debug, Clone)]
struct Known {
    /// When its last scan started.
    last: OffsetDateTime,
    /// A scan of it runs now.
    running: bool,
    /// The outcome of its newest scans, newest first: the error reason of a failed one, else its
    /// status.
    recent: Vec<String>,
}

/// One place the sweep may scan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Candidate {
    /// When it was last scanned; `None` when never.
    pub(crate) last: Option<OffsetDateTime>,
    pub(crate) workspace: String,
    pub(crate) kind: String,
    pub(crate) id: String,
}

/// Whether a place's newest scans say it vanished: the last [`VANISHED_AFTER`] all answered
/// "no such place".
pub(crate) fn vanished(recent: &[String]) -> bool {
    recent.len() >= VANISHED_AFTER && recent.iter().take(VANISHED_AFTER).all(|r| r == NOT_FOUND)
}

/// The minutes between two scheduled scans of a place: the longer of the workspace's period and
/// the one its source asks for ([`ever_one_discovery_api::DiscoverySource::scan_period`], rounded
/// up to whole minutes).
pub(crate) fn effective_period(workspace_minutes: u32, source: Option<Duration>) -> i64 {
    let source = source.map_or(0, |d| d.as_secs().div_ceil(60));
    i64::from(workspace_minutes).max(i64::try_from(source).unwrap_or(i64::MAX))
}

/// The due places, the one scanned longest ago (or never) first, whatever its workspace.
pub(crate) fn due_order(mut due: Vec<Candidate>) -> Vec<Candidate> {
    due.sort_by(|a, b| {
        a.last
            .cmp(&b.last)
            .then_with(|| (&a.workspace, &a.kind, &a.id).cmp(&(&b.workspace, &b.kind, &b.id)))
    });
    due
}

/// Closes the scans a dead process left `running` (of one workspace, or of all).
async fn close_abandoned(pool: &sqlx::PgPool, only: Option<WorkspaceId>) -> Result<u64, OneError> {
    sqlx::query(
        "UPDATE p_discovery.scans
            SET status = 'failed', finished_at = now(), error_reason = 'scan_abandoned',
                error = 'the scan did not finish (its process stopped)'
          WHERE status = 'running'
            AND started_at < now() - make_interval(secs => $1::double precision)
            AND ($2::text IS NULL OR workspace_id = $2)",
    )
    .bind(i64::try_from(ABANDONED_AFTER.as_secs()).unwrap_or(300))
    .bind(only.map(|w| w.to_string()))
    .execute(pool)
    .await
    .map(|r| r.rows_affected())
    .map_err(pg)
}

/// What the scans table knows of each place (of one workspace, or of all).
async fn known(
    pool: &sqlx::PgPool,
    only: Option<WorkspaceId>,
) -> Result<BTreeMap<(String, String, String), Known>, OneError> {
    let rows = sqlx::query(
        "SELECT workspace_id, source_kind, source_id, max(started_at) AS last,
                bool_or(status = 'running'
                        AND started_at > now() - make_interval(secs => $2::double precision)) AS running,
                (array_agg(coalesce(error_reason, status) ORDER BY started_at DESC, id DESC))[1:$3]
                    AS recent
           FROM p_discovery.scans
          WHERE ($1::text IS NULL OR workspace_id = $1)
          GROUP BY workspace_id, source_kind, source_id",
    )
    .bind(only.map(|w| w.to_string()))
    .bind(i64::try_from(ABANDONED_AFTER.as_secs()).unwrap_or(300))
    .bind(i32::try_from(VANISHED_AFTER).unwrap_or(3))
    .fetch_all(pool)
    .await
    .map_err(pg)?;
    let mut out = BTreeMap::new();
    for r in &rows {
        out.insert(
            (
                r.try_get("workspace_id").map_err(pg)?,
                r.try_get("source_kind").map_err(pg)?,
                r.try_get("source_id").map_err(pg)?,
            ),
            Known {
                last: r.try_get("last").map_err(pg)?,
                running: r
                    .try_get::<Option<bool>, _>("running")
                    .map_err(pg)?
                    .unwrap_or(false),
                recent: r
                    .try_get::<Option<Vec<String>>, _>("recent")
                    .map_err(pg)?
                    .unwrap_or_default(),
            },
        );
    }
    Ok(out)
}

/// One pass of scheduled scans; answers how many scans it started.
///
/// # Errors
/// Storage failures; a source's refusal is logged and the sweep goes on.
pub(crate) async fn sweep(deps: &Deps, only: Option<WorkspaceId>) -> Result<usize, OneError> {
    let closed = close_abandoned(&deps.pool, only).await?;
    if closed > 0 {
        tracing::info!(
            closed,
            "discovery: closed scans a stopped process left running"
        );
    }
    let period = deps.settings.scan_period_minutes;
    if period == 0 {
        return Ok(0);
    }
    let started = tokio::time::Instant::now();
    let known = known(&deps.pool, only).await?;
    let workspaces: BTreeSet<String> = known.keys().map(|(ws, _, _)| ws.clone()).collect();
    let now = OffsetDateTime::now_utc();
    // A source may ask for a longer period than the workspace's (spec 081 decision 5: an account
    // is scanned hourly); the longer one wins.
    let due_before = |kind: &str| {
        now - time::Duration::minutes(effective_period(
            period,
            deps.sources.get(kind).and_then(|s| s.scan_period()),
        ))
    };
    let mut due = Vec::new();
    for ws in &workspaces {
        let Ok(workspace) = ws.parse::<WorkspaceId>() else {
            continue;
        };
        // The places to consider: listed and online, or scanned before, not listed, and not
        // vanished.
        let mut places: BTreeSet<(String, String)> = BTreeSet::new();
        let mut listed: BTreeSet<(String, String)> = BTreeSet::new();
        for source in deps.sources.all() {
            match source.list(workspace).await {
                Ok(refs) => {
                    for place in refs {
                        listed.insert((place.kind.clone(), place.id.clone()));
                        if place.online {
                            places.insert((place.kind, place.id));
                        }
                    }
                }
                Err(e) => tracing::warn!(kind = source.kind(), error = %e,
                    "discovery: a source could not list its places"),
            }
        }
        for ((w, kind, id), state) in &known {
            if w == ws && !listed.contains(&(kind.clone(), id.clone())) && !vanished(&state.recent)
            {
                places.insert((kind.clone(), id.clone()));
            }
        }
        for (kind, id) in places {
            let state = known.get(&(ws.clone(), kind.clone(), id.clone()));
            let due_before = due_before(&kind);
            if state.is_some_and(|k| k.running || k.last > due_before) {
                continue;
            }
            due.push(Candidate {
                last: state.map(|k| k.last),
                workspace: ws.clone(),
                kind,
                id,
            });
        }
    }
    let mut scanned = 0;
    for place in due_order(due) {
        if started.elapsed() > SWEEP_BUDGET {
            break;
        }
        let Ok(workspace) = place.workspace.parse::<WorkspaceId>() else {
            continue;
        };
        match scan::run(
            deps,
            workspace,
            &Requester::Schedule,
            &place.kind,
            &place.id,
        )
        .await
        {
            Ok(_) => scanned += 1,
            // The place is being adopted: its claim does not wait, the place stays due, and the run
            // goes on to the next one.
            Err(e)
                if crate::errors::reason_of(&e)
                    == Some(crate::errors::Reason::AdoptionUnderWay) =>
            {
                tracing::debug!(kind = %place.kind, id = %place.id,
                    "discovery: a scheduled scan waits for an adoption of its place, until the next run");
            }
            Err(e) => {
                tracing::info!(kind = %place.kind, id = %place.id, error = %e,
                    "discovery: a scheduled scan did not complete");
            }
        }
    }
    Ok(scanned)
}

/// `discovery.retention`.
pub(crate) struct Retention(pub(crate) Deps);

#[async_trait]
impl JobHandler for Retention {
    fn kind(&self) -> &'static str {
        RETENTION
    }

    async fn run(&self, _payload: Value) -> JobOutcome {
        match retain(&self.0).await {
            Ok(_) => JobOutcome::Done,
            Err(e) => JobOutcome::from(e),
        }
    }
}

/// What one retention pass removed.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Retained {
    pub(crate) scans: u64,
    pub(crate) events: u64,
    pub(crate) items: u64,
}

/// Runs `sql` (a statement that touches at most a batch of rows) until it touches none.
async fn in_batches(pool: &sqlx::PgPool, sql: &'static str, bind: i64) -> Result<u64, OneError> {
    let mut total = 0;
    loop {
        let done = sqlx::query(sql)
            .bind(bind)
            .execute(pool)
            .await
            .map_err(pg)?
            .rows_affected();
        total += done;
        if done == 0 {
            return Ok(total);
        }
    }
}

/// One retention pass (see the module's rules).
///
/// # Errors
/// Storage failures.
pub(crate) async fn retain(deps: &Deps) -> Result<Retained, OneError> {
    let pool = &deps.pool;
    let scans = in_batches(
        pool,
        "DELETE FROM p_discovery.scans WHERE id IN (
             SELECT id FROM (
                 SELECT id, row_number() OVER (PARTITION BY workspace_id, source_kind, source_id
                                               ORDER BY started_at DESC, id DESC) AS n
                   FROM p_discovery.scans) ranked
              WHERE ranked.n > $1 LIMIT 5000)",
        KEEP_SCANS,
    )
    .await?;
    let events = in_batches(
        pool,
        "DELETE FROM p_discovery.item_events WHERE id IN (
             SELECT id FROM p_discovery.item_events
              WHERE at < now() - make_interval(days => $1::int) LIMIT 5000)",
        i64::from(KEEP_EVENT_DAYS),
    )
    .await?;
    let items = in_batches(
        pool,
        "DELETE FROM p_discovery.items WHERE id IN (
             SELECT i.id FROM p_discovery.items i
              WHERE i.gone_at < now() - make_interval(days => $1::int)
                AND NOT EXISTS (SELECT 1 FROM p_discovery.adoptions a WHERE a.item_id = i.id)
              LIMIT 5000)",
        i64::from(KEEP_GONE_DAYS),
    )
    .await?;
    Ok(Retained {
        scans,
        events,
        items,
    })
}

/// `discovery.orphans`. A payload `{"workspace": "<id>"}` sweeps one workspace only;
/// `{"max_removals": n}` lowers both caps to `n` for this run (an operator's careful first step).
pub(crate) struct Orphans(pub(crate) Deps);

/// How many removals an orphan sweep may still make, in all and per workspace.
#[derive(Debug)]
pub(crate) struct Budget {
    per_run: usize,
    per_workspace: usize,
    used: BTreeMap<String, usize>,
    total: usize,
}

impl Budget {
    /// [`MAX_REMOVALS_PER_RUN`] and [`MAX_REMOVALS_PER_WORKSPACE`], each lowered to `at_most`.
    pub(crate) fn new(at_most: Option<usize>) -> Self {
        let cap = |max: usize| at_most.map_or(max, |n| n.min(max));
        Self {
            per_run: cap(MAX_REMOVALS_PER_RUN),
            per_workspace: cap(MAX_REMOVALS_PER_WORKSPACE),
            used: BTreeMap::new(),
            total: 0,
        }
    }

    /// The budget a payload asks for (`max_removals`: a positive integer, or none).
    ///
    /// # Errors
    /// A `max_removals` that is not a positive integer.
    pub(crate) fn of(payload: &Value) -> Result<Self, String> {
        match &payload["max_removals"] {
            Value::Null => Ok(Self::new(None)),
            n => n
                .as_u64()
                .filter(|n| *n > 0)
                .map(|n| Self::new(Some(usize::try_from(n).unwrap_or(usize::MAX))))
                .ok_or_else(|| {
                    format!("the payload's `max_removals` ({n}) is not a positive integer")
                }),
        }
    }

    /// Whether one more removal in `workspace` fits; it is counted when it does.
    pub(crate) fn take(&mut self, workspace: &str) -> bool {
        let used = self.used.entry(workspace.to_owned()).or_default();
        if self.total >= self.per_run || *used >= self.per_workspace {
            return false;
        }
        *used += 1;
        self.total += 1;
        true
    }

    /// Whether the run's cap is reached.
    pub(crate) const fn spent(&self) -> bool {
        self.total >= self.per_run
    }
}

#[async_trait]
impl JobHandler for Orphans {
    fn kind(&self) -> &'static str {
        ORPHANS
    }

    fn max_attempts(&self) -> i32 {
        // The next hour's sweep does the same work.
        1
    }

    async fn run(&self, payload: Value) -> JobOutcome {
        let (only, mut budget) = match (only_workspace(&payload), Budget::of(&payload)) {
            (Ok(only), Ok(budget)) => (only, budget),
            (Err(why), _) | (_, Err(why)) => return JobOutcome::Park(why),
        };
        match orphans(&self.0, only, &mut budget).await {
            Ok(removed) => {
                if removed > 0 {
                    tracing::info!(
                        removed,
                        "discovery: removed adopted resources no adoption names"
                    );
                }
                JobOutcome::Done
            }
            Err(e) => JobOutcome::from(e),
        }
    }
}

/// One orphan sweep (of one workspace, or of all); answers how many resources it removed, at most
/// what `budget` allows. Without the resource model there is nothing to sweep. Running it again
/// finds nothing more, once no cap stops it.
///
/// # Errors
/// Storage failures and the resource model's; a resource it cannot remove is logged and the
/// sweep goes on.
pub(crate) async fn orphans(
    deps: &Deps,
    only: Option<WorkspaceId>,
    budget: &mut Budget,
) -> Result<usize, OneError> {
    if !deps.resources.is_installed() {
        return Ok(0);
    }
    let mut removed = 0;
    let mut capped: BTreeSet<String> = BTreeSet::new();
    let mut after: Option<String> = None;
    loop {
        let mut query = OwnedQuery::new(crate::PLUGIN, crate::ADOPTED_KIND, ORPHAN_AFTER);
        if let Some(workspace) = only {
            query = query.in_workspace(workspace);
        }
        if let Some(id) = &after {
            query = query.after(id.clone());
        }
        let page = match deps.resources.list_owned(query).await {
            Ok(page) => page,
            Err(OneError::NotConfigured(_)) => return Ok(removed),
            Err(e) => return Err(e),
        };
        let Some(last) = page.last() else {
            return Ok(removed);
        };
        after = Some(last.id.clone());
        let full = page.len() >= usize::try_from(OwnedQuery::PAGE).unwrap_or(usize::MAX);
        // Which of them no adoption in force names, in the resource's own workspace.
        let ids: Vec<String> = page.iter().map(|r| r.id.clone()).collect();
        let workspaces: Vec<String> = page.iter().map(|r| r.workspace.to_string()).collect();
        let orphaned: Vec<(String, String)> = sqlx::query_as(
            "SELECT o.id, o.ws FROM unnest($1::text[], $2::text[]) AS o(id, ws)
              WHERE NOT EXISTS (SELECT 1 FROM p_discovery.adoptions a
                                 WHERE a.workspace_id = o.ws AND a.resource = o.id
                                   AND a.released_at IS NULL)
              ORDER BY o.id",
        )
        .bind(&ids)
        .bind(&workspaces)
        .fetch_all(&deps.pool)
        .await
        .map_err(pg)?;
        for (id, ws) in orphaned {
            let Ok(workspace) = ws.parse::<WorkspaceId>() else {
                continue;
            };
            if !budget.take(&ws) {
                if budget.spent() {
                    tracing::warn!(
                        removed,
                        "discovery: the orphan sweep reached its cap for one run; the rest wait \
                         for the next run"
                    );
                    return Ok(removed);
                }
                if capped.insert(ws.clone()) {
                    tracing::warn!(
                        workspace = %ws,
                        "discovery: the orphan sweep reached its cap for this workspace in one \
                         run; the rest wait for the next run"
                    );
                }
                continue;
            }
            let by = OwnedBy::new(crate::PLUGIN, workspace, Principal::System);
            match deps
                .resources
                .remove_owned(&by, crate::ADOPTED_KIND, &id)
                .await
            {
                Ok(()) => {
                    tracing::info!(resource = %id, workspace = %ws,
                        "discovery: removed an adopted resource no adoption names");
                    removed += 1;
                }
                Err(e) => tracing::warn!(resource = %id, workspace = %ws, error = %e,
                    "discovery: an adopted resource no adoption names was not removed"),
            }
        }
        if !full {
            return Ok(removed);
        }
    }
}

#[cfg(test)]
mod tests {
    use time::OffsetDateTime;

    use serde_json::json;

    use super::{Budget, Candidate, due_order, only_workspace, vanished};

    /// One run removes at most so many per workspace and in all,
    /// and a payload may lower both (never raise them).
    #[test]
    fn an_orphan_sweep_removes_at_most_its_caps() {
        let mut budget = Budget::new(Some(3));
        let took: Vec<bool> = ["a", "a", "a", "a", "b"]
            .iter()
            .map(|ws| budget.take(ws))
            .collect();
        assert_eq!(took, [true, true, true, false, false], "3 in all");
        assert!(budget.spent());

        let mut budget = Budget::new(None);
        let a = (0..=super::MAX_REMOVALS_PER_WORKSPACE)
            .filter(|_| budget.take("a"))
            .count();
        assert_eq!(a, super::MAX_REMOVALS_PER_WORKSPACE, "per workspace");
        assert!(
            !budget.spent() && budget.take("b"),
            "another workspace goes on"
        );
        let mut total = super::MAX_REMOVALS_PER_WORKSPACE + 1;
        for ws in 0..100 {
            total += (0..super::MAX_REMOVALS_PER_WORKSPACE)
                .filter(|_| budget.take(&format!("w{ws}")))
                .count();
        }
        assert_eq!(total, super::MAX_REMOVALS_PER_RUN, "in all");
        assert!(budget.spent());

        assert!(Budget::of(&json!({})).is_ok());
        assert_eq!(
            Budget::of(&json!({ "max_removals": 2 }))
                .unwrap()
                .per_workspace,
            2
        );
        assert_eq!(
            Budget::of(&json!({ "max_removals": 1_000_000 }))
                .unwrap()
                .per_run,
            super::MAX_REMOVALS_PER_RUN,
            "never raised"
        );
        for bad in [json!(0), json!(-1), json!("2"), json!(1.5)] {
            assert!(
                Budget::of(&json!({ "max_removals": bad })).is_err(),
                "{bad}"
            );
        }
    }

    /// A payload's `workspace` that is not a workspace id is
    /// refused, never taken as every workspace.
    #[test]
    fn a_payload_workspace_that_does_not_parse_is_refused() {
        assert_eq!(only_workspace(&json!({})), Ok(None));
        assert!(only_workspace(&json!({ "workspace": "nope" })).is_err());
        assert!(only_workspace(&json!({ "workspace": 7 })).is_err());
        assert!(only_workspace(&json!({ "workspace": "" })).is_err());
    }

    /// The sweep never races an adoption still being recorded: it leaves resources younger than
    /// an adoption may take, with room to spare, whatever the deadline is set to.
    #[test]
    fn the_orphan_sweep_waits_well_past_an_adoptions_deadline() {
        assert!(super::ORPHAN_AFTER >= crate::adopt::LONGEST_ADOPT_DEADLINE * 4);
        assert!(crate::adopt::LONGEST_ADOPT_DEADLINE >= crate::adopt::ADOPT_DEADLINE);
        assert!(
            super::schedules()
                .iter()
                .any(|s| s.kind == super::ORPHANS && s.every == super::ORPHAN_AFTER)
        );
    }

    fn place(ws: &str, id: &str, minutes_ago: Option<i64>) -> Candidate {
        Candidate {
            last: minutes_ago.map(|m| {
                OffsetDateTime::UNIX_EPOCH + time::Duration::days(20_000)
                    - time::Duration::minutes(m)
            }),
            workspace: ws.into(),
            kind: "node".into(),
            id: id.into(),
        }
    }

    #[test]
    fn due_places_go_oldest_first_across_workspaces() {
        let due = vec![
            place("ws-a", "fresh", Some(16)),
            place("ws-a", "older", Some(40)),
            place("ws-z", "oldest", Some(300)),
            place("ws-z", "new", None),
        ];
        let order: Vec<String> = due_order(due).into_iter().map(|c| c.id).collect();
        // Never scanned first, then by age: workspace `ws-z` is not left for the end.
        assert_eq!(order, ["new", "oldest", "older", "fresh"]);
    }

    #[test]
    fn a_source_period_longer_than_the_workspace_one_wins() {
        use std::time::Duration;

        use super::effective_period;
        assert_eq!(effective_period(15, Some(Duration::from_mins(60))), 60);
        // Control: a source without a period, or a shorter one, keeps the workspace's.
        assert_eq!(effective_period(15, None), 15);
        assert_eq!(effective_period(15, Some(Duration::from_mins(5))), 15);
        assert_eq!(
            effective_period(15, Some(Duration::from_secs(3601))),
            61,
            "rounded up"
        );
    }

    #[test]
    fn a_place_vanished_after_three_not_found_answers_in_a_row() {
        let r = |all: &[&str]| all.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        assert!(vanished(&r(&["not_found", "not_found", "not_found"])));
        assert!(vanished(&r(&["not_found", "not_found", "not_found", "ok"])));
        // Controls: fewer, or broken by another answer, or an older streak.
        assert!(!vanished(&r(&["not_found", "not_found"])));
        assert!(!vanished(&r(&["not_found", "source_offline", "not_found"])));
        assert!(!vanished(&r(&[
            "ok",
            "not_found",
            "not_found",
            "not_found"
        ])));
    }
}
