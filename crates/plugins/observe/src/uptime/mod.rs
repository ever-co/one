//! Uptime checks (spec 037 / H16 decisions 29-30): checks of a URL, a port, a
//! certificate, a name or a heartbeat ([`check`]), run from One's probe role ([`probe`]), their
//! state and incidents ([`record`]), and the API ([`api`]).
//!
//! - One long-lived `observe.uptime_probe` program per workspace with enabled checks (group
//!   `observe-uptime`) wakes every [`EVERY`], claims its due checks by moving their `next_run_at`
//!   (`FOR UPDATE SKIP LOCKED`, [`CLAIM`] at a time), runs them outside any transaction, and then
//!   writes their results, incidents and events.
//! - `uptime.down` and `uptime.up` are outbox events on `observe:<workspace>`; H17 routes them
//!   (declared here): `down` at warning, resolved by `up`, deduplicated by check. (Critical for a
//!   production route's check comes with part 2's automatic checks, which know the
//!   environment.)
//! - The job `observe.uptime` (every minute) starts the program of every workspace with enabled
//!   checks; making a check starts it too.
//! - Every public route of a production resource gets an automatic check ([`auto`]); an
//!   automatic check's `uptime.down` is critical (it carries `environment_kind: production`).
//! - The nodes' `probe.run` vantage points come with part 2c.

use std::time::Duration;

use async_trait::async_trait;
use ever_one_core::{OneError, WorkspaceId};
use ever_one_notify_api::{EventSpec, NotifyEvents, Severity, SpecError};
use ever_one_plugin_api::{JobHandler, JobOutcome};
use ever_one_programs::{Flow, OnConflict, Program, Spec, StepCx, StepError, StepResult};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use time::OffsetDateTime;

use crate::Deps;

pub(crate) mod api;
pub mod auto;
pub mod check;
pub mod probe;
pub mod record;

pub(crate) use record::FIELDS;

/// The job that keeps the programs running.
pub(crate) const TICK_JOB: &str = "observe.uptime";
/// How often a workspace's due checks are claimed.
pub const EVERY: Duration = Duration::from_secs(5);
/// The most checks one claim runs.
pub const CLAIM: i64 = 20;
pub use check::ONE;

const CATEGORY: &str = "uptime";
const NOTICE_FIELDS: &[(&str, &str)] = &[
    ("check", "Check"),
    ("summary", "Summary"),
    ("kind", "Kind"),
    ("target", "Target"),
    ("cause", "Cause"),
    ("check_id", "Check id"),
];
const DEDUPE: &[&str] = &["check_id"];

const fn spec(
    event_type: &'static str,
    default_severity: Severity,
    title: &'static str,
) -> EventSpec {
    EventSpec {
        event_type,
        category: CATEGORY,
        default_severity,
        production_severity: None,
        severity_field: None,
        title,
        summary: "{summary}",
        link: Some("/uptime"),
        fields: NOTICE_FIELDS,
        default_on: true,
        resolved_by: None,
        dedupe_by: DEDUPE,
        quiet_when: None,
        read_permission: Some("observe:read"),
    }
}

/// The uptime events of H17's catalogue (category `uptime`): `down`, resolved by `up`.
pub(crate) fn events() -> [EventSpec; 2] {
    [
        EventSpec {
            production_severity: Some(Severity::Critical),
            resolved_by: Some("uptime.up"),
            ..spec("uptime.down", Severity::Warning, "{check} is down")
        },
        spec("uptime.up", Severity::Success, "{check} is up again"),
    ]
}

/// Declares the uptime events.
///
/// # Errors
/// A declaration whose templates name a field it does not allow.
pub(crate) fn declare(events: &NotifyEvents) -> Result<(), SpecError> {
    for spec in self::events() {
        events.register(spec)?;
    }
    Ok(())
}

/// Starts `workspace`'s probe unless it runs (a failure is only logged: the job tries again).
pub(crate) async fn run(deps: &Deps, workspace: WorkspaceId) {
    if let Err(e) = start(deps, workspace).await {
        tracing::warn!(%workspace, error = %e, "the uptime probe did not start");
    }
}

async fn start(deps: &Deps, workspace: WorkspaceId) -> Result<(), OneError> {
    let Some(programs) = &deps.programs else {
        return Ok(());
    };
    let subject = workspace.to_string();
    let mut tx = deps.pool.begin().await.map_err(crate::pg)?;
    let started = programs
        .start::<Probe>(
            &mut tx,
            Some(&subject),
            &Watch {
                workspace: subject.clone(),
            },
            ever_one_programs::StartOptions {
                workspace: Some(workspace),
                created_by: None,
                on_conflict: None,
            },
        )
        .await;
    match started {
        Ok(_) => tx.commit().await.map_err(crate::pg),
        // It runs: it carries on.
        Err(OneError::Conflict(_)) => Ok(()),
        Err(e) => Err(e),
    }
}

/// The program's memory: its workspace.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Watch {
    workspace: String,
}

/// Claims `workspace`'s checks due at `now`, moving each one's next run an interval on (the rows
/// another replica claims are skipped).
///
/// # Errors
/// The database's failures.
pub async fn claim(
    pool: &sqlx::PgPool,
    workspace: WorkspaceId,
    now: OffsetDateTime,
    loopback: bool,
) -> Result<Vec<check::Check>, OneError> {
    let rows = sqlx::query(
        "UPDATE p_observe.uptime_checks c
            SET next_run_at = $2 + make_interval(secs => c.interval_s)
          WHERE c.id IN (SELECT id FROM p_observe.uptime_checks
                          WHERE workspace_id = $1 AND enabled AND next_run_at <= $2
                          ORDER BY next_run_at LIMIT $3 FOR UPDATE SKIP LOCKED)
          RETURNING c.*",
    )
    .bind(workspace.to_string())
    .bind(now)
    .bind(CLAIM)
    .fetch_all(pool)
    .await
    .map_err(crate::pg)?;
    Ok(rows
        .iter()
        .filter_map(|r| check::Check::from_row(r, loopback))
        .collect())
}

/// Runs `checks` at their vantage points, all at once: each check's round.
pub async fn rounds(
    probe: &probe::Probe,
    checks: &[check::Check],
    now: OffsetDateTime,
) -> Vec<record::Round> {
    futures_util::future::join_all(checks.iter().map(|c| async move {
        let at = futures_util::future::join_all(
            c.vantages
                .iter()
                .map(|v| async move { (v.clone(), probe.at(c, v, now).await) }),
        )
        .await;
        record::Round { at }
    }))
    .await
}

/// `observe.uptime_probe`: a workspace's due checks every [`EVERY`], until it has none enabled.
pub(crate) struct Probe(pub(crate) Deps);

#[async_trait]
impl Program for Probe {
    const KIND: &'static str = "observe.uptime_probe";
    type State = Watch;

    fn spec(&self) -> Spec {
        Spec {
            start: "probe",
            group: Some("observe-uptime"),
            on_conflict: OnConflict::Refuse,
            ..Spec::DEFAULT
        }
    }

    async fn step(&self, cx: &mut StepCx<'_>, state: &mut Watch) -> StepResult {
        let deps = &self.0;
        let now = cx.now();
        let transient = |e: OneError| StepError::transient(e.to_string());
        let Ok(workspace) = state.workspace.parse::<WorkspaceId>() else {
            return Flow::done(&json!({ "stopped": "no workspace" }));
        };
        let pool = cx.pool().clone();
        let enabled: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM p_observe.uptime_checks
                             WHERE workspace_id = $1 AND enabled)",
        )
        .bind(workspace.to_string())
        .fetch_one(&pool)
        .await
        .map_err(|e| transient(crate::pg(e)))?;
        if !enabled {
            return Flow::done(&json!({ "stopped": "no enabled checks" }));
        }
        let checks = claim(&pool, workspace, now, deps.loopback)
            .await
            .map_err(transient)?;
        if !checks.is_empty() {
            let rounds = rounds(&deps.probe(), &checks, now).await;
            let conn = cx.tx().await?;
            let mut events = Vec::new();
            for (check, round) in checks.iter().zip(&rounds) {
                events.extend(
                    record::record(conn, check, round, now)
                        .await
                        .map_err(transient)?,
                );
            }
            for e in events {
                cx.emit(e);
            }
        }
        Ok(Flow::sleep(now, EVERY))
    }
}

/// `observe.uptime` (every minute).
pub(crate) struct Tick(pub(crate) Deps);

#[async_trait]
impl JobHandler for Tick {
    fn kind(&self) -> &'static str {
        TICK_JOB
    }

    async fn run(&self, _payload: Value) -> JobOutcome {
        match tick(&self.0).await {
            Ok(()) => JobOutcome::Done,
            Err(e) => JobOutcome::Retry(e.to_string()),
        }
    }
}

async fn tick(deps: &Deps) -> Result<(), OneError> {
    let workspaces: Vec<String> = sqlx::query_scalar(
        "SELECT DISTINCT workspace_id FROM p_observe.uptime_checks WHERE enabled",
    )
    .fetch_all(&deps.pool)
    .await
    .map_err(crate::pg)?;
    for w in workspaces {
        if let Ok(workspace) = w.parse::<WorkspaceId>() {
            start(deps, workspace).await?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_uptime_events_declare() {
        let events = ever_one_notify_api::NotifyEvents::default();
        super::declare(&events).unwrap();
        assert!(events.contains("uptime.down"));
        assert_eq!(
            events.opener_of("uptime.up").map(|o| o.event_type),
            Some("uptime.down")
        );
        for spec in super::events() {
            for (field, _) in spec.fields {
                assert!(super::FIELDS.contains(field), "{field}");
            }
        }
    }
}
