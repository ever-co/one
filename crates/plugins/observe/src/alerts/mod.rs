//! Alerts (spec 037 / H16 decisions 25–28): rules over the metrics store, one
//! long-lived `observe.alerts_evaluate` program per workspace that has enabled rules (every 30 s), the
//! state machine of [`state`], silences and acknowledgements, and the default rules of
//! [`rule::builtins`].
//!
//! - Every shown transition is an outbox event on `observe:<workspace>`: `alert.pending`,
//!   `alert.firing`, `alert.resolved`, `alert.flapping` and `alert.inactive` (a pending alert
//!   that stopped holding). H17 routes the four of its catalogue, which this module declares in
//!   `NotifyEvents`; one under a silence carries `silenced: true`, which H17 reads as "write no
//!   notice" (`EventSpec::quiet_when`).
//! - Acknowledging a firing alert appends H17's `notify.acknowledged` for it, which holds its
//!   repeats until it resolves and tells the channels that track conditions.
//! - The job `observe.alerts` (every minute) makes the default rules of every workspace with
//!   metrics that lacks them (listing a workspace's rules makes them too), starts the program of
//!   every workspace with enabled rules, and drops inactive and resolved alerts after a day.

use std::time::Duration;

use async_trait::async_trait;
use ever_one_core::{OneError, WorkspaceId};
use ever_one_notify_api::{EventSpec, NotifyEvents, Severity, SpecError};
use ever_one_plugin_api::{JobHandler, JobOutcome};
use ever_one_programs::{Flow, OnConflict, Program, Spec, StepCx, StepError, StepResult};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::Deps;

pub(crate) mod api;
pub mod evaluate;
pub mod rule;
pub mod state;

/// The job that keeps the programs running.
pub(crate) const TICK_JOB: &str = "observe.alerts";
/// How often a workspace's rules are evaluated.
pub const EVERY: Duration = Duration::from_secs(30);

/// The fields an alert event carries (the topic's allow-list and H17's).
pub(crate) const FIELDS: &[&str] = &[
    "workspace_id",
    "rule_id",
    "rule",
    "severity",
    "state",
    "labels",
    "labels_hash",
    "summary",
    "value",
    "threshold",
    "runbook_url",
    "project",
    "environment",
    "resource",
    "node",
    "silenced",
];

/// The fields of an alert's `notify.acknowledged`.
pub(crate) const ACK_FIELDS: &[&str] = &[
    "workspace_id",
    "event_type",
    "rule_id",
    "rule",
    "labels_hash",
    "acked_by",
];

const CATEGORY: &str = "alerts";
const NOTICE_FIELDS: &[(&str, &str)] = &[
    ("rule", "Rule"),
    ("severity", "Severity"),
    ("summary", "Summary"),
    ("value", "Value"),
    ("threshold", "Threshold"),
    ("rule_id", "Rule id"),
    ("labels_hash", "Alert"),
];
const DEDUPE: &[&str] = &["rule_id", "labels_hash"];

const fn spec(
    event_type: &'static str,
    default_severity: Severity,
    title: &'static str,
    default_on: bool,
) -> EventSpec {
    EventSpec {
        event_type,
        category: CATEGORY,
        default_severity,
        production_severity: None,
        severity_field: None,
        title,
        summary: "{summary}",
        link: Some("/alerts"),
        fields: NOTICE_FIELDS,
        default_on,
        resolved_by: None,
        dedupe_by: DEDUPE,
        quiet_when: Some("silenced"),
        read_permission: Some("observe:read"),
    }
}

/// The alert events of H17's catalogue (spec 038 decision 10, category `alerts`): `firing` at
/// the rule's severity, resolved by `alert.resolved`; `pending` is off by default.
pub(crate) fn events() -> [EventSpec; 4] {
    [
        spec("alert.pending", Severity::Info, "{rule} is pending", false),
        EventSpec {
            severity_field: Some("severity"),
            resolved_by: Some("alert.resolved"),
            ..spec("alert.firing", Severity::Warning, "{rule} is firing", true)
        },
        spec("alert.resolved", Severity::Success, "{rule} resolved", true),
        spec(
            "alert.flapping",
            Severity::Warning,
            "{rule} is flapping",
            true,
        ),
    ]
}

/// Declares the alert events.
///
/// # Errors
/// A declaration whose templates name a field it does not allow.
pub(crate) fn declare(events: &NotifyEvents) -> Result<(), SpecError> {
    for spec in self::events() {
        events.register(spec)?;
    }
    Ok(())
}

/// Makes the default rules `workspace` does not have. A default rule's id is derived from its
/// workspace and key, so making them twice makes nothing; one whose name a rule of the workspace
/// already has is not made.
///
/// # Errors
/// The database's failures.
pub async fn defaults(pool: &sqlx::PgPool, workspace: WorkspaceId) -> Result<u64, OneError> {
    let mut made = 0;
    for b in rule::builtins() {
        made += sqlx::query(
            "INSERT INTO p_observe.alert_rules (id, workspace_id, name, scope, kind, expr, for_s,
                    resolve_for_s, severity, summary, builtin)
             SELECT 'alr_' || substr(md5($7 || ':' || $1), 1, 26), $7, $2, '{}', 'metric', $3, $4,
                    60, $5, $6, $1
              WHERE NOT EXISTS (SELECT 1 FROM p_observe.alert_rules r
                                 WHERE r.workspace_id = $7 AND r.builtin = $1)
             ON CONFLICT DO NOTHING",
        )
        .bind(b.key)
        .bind(b.name)
        .bind(serde_json::to_value(&b.expr).unwrap_or_default())
        .bind(i32::try_from(b.for_s).unwrap_or(i32::MAX))
        .bind(b.severity.as_str())
        .bind(b.summary)
        .bind(workspace.to_string())
        .execute(pool)
        .await
        .map_err(crate::pg)?
        .rows_affected();
    }
    Ok(made)
}

/// Starts `workspace`'s program unless it runs (a failure is only logged: the job tries again).
pub(crate) async fn run(deps: &Deps, workspace: WorkspaceId) {
    if let Err(e) = start(deps, workspace).await {
        tracing::warn!(%workspace, error = %e, "the alerts program did not start");
    }
}

async fn start(deps: &Deps, workspace: WorkspaceId) -> Result<(), OneError> {
    let Some(programs) = &deps.programs else {
        return Ok(());
    };
    let subject = workspace.to_string();
    let mut tx = deps.pool.begin().await.map_err(crate::pg)?;
    let started = programs
        .start::<Evaluate>(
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

/// `observe.alerts_evaluate`: a workspace's enabled rules every [`EVERY`], until it has none.
pub(crate) struct Evaluate(pub(crate) Deps);

#[async_trait]
impl Program for Evaluate {
    const KIND: &'static str = "observe.alerts_evaluate";
    type State = Watch;

    fn spec(&self) -> Spec {
        Spec {
            start: "evaluate",
            group: Some("observe-alerts"),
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
        let Some(store) = deps.stores.get() else {
            return Flow::done(&json!({ "stopped": "no metrics store" }));
        };
        let pool = cx.pool().clone();
        let rules = evaluate::rules(&pool, workspace).await.map_err(transient)?;
        if rules.is_empty() {
            return Flow::done(&json!({ "stopped": "no enabled rules" }));
        }
        let conn = cx.tx().await?;
        let events = evaluate::evaluate(
            &pool,
            conn,
            (store.as_ref(), &deps.log_counts),
            workspace,
            &rules,
            now,
        )
        .await
        .map_err(transient)?;
        for e in events {
            cx.emit(e);
        }
        Ok(Flow::sleep(now, EVERY))
    }
}

/// `observe.alerts` (every minute).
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
    // Workspaces with metrics and fewer default rules than there are.
    let short: Vec<String> = sqlx::query_scalar(
        "SELECT DISTINCT s.workspace_id FROM p_observe.series s
          WHERE (SELECT count(*) FROM p_observe.alert_rules r
                  WHERE r.workspace_id = s.workspace_id AND r.builtin IS NOT NULL) < $1",
    )
    .bind(i64::try_from(rule::builtins().len()).unwrap_or(i64::MAX))
    .fetch_all(&deps.pool)
    .await
    .map_err(crate::pg)?;
    for w in short {
        if let Ok(workspace) = w.parse::<WorkspaceId>() {
            defaults(&deps.pool, workspace).await?;
        }
    }
    sqlx::query(
        "DELETE FROM p_observe.alert_states
          WHERE state IN ('inactive', 'resolved') AND since < now() - interval '1 day'",
    )
    .execute(&deps.pool)
    .await
    .map_err(crate::pg)?;
    let workspaces: Vec<String> =
        sqlx::query_scalar("SELECT DISTINCT workspace_id FROM p_observe.alert_rules WHERE enabled")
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
    fn the_alert_events_declare() {
        let events = ever_one_notify_api::NotifyEvents::default();
        super::declare(&events).unwrap();
        assert!(events.contains("alert.firing"));
        assert_eq!(
            events.opener_of("alert.resolved").map(|o| o.event_type),
            Some("alert.firing")
        );
        for spec in super::events() {
            for (field, _) in spec.fields {
                assert!(super::FIELDS.contains(field), "{field}");
            }
        }
    }
}
