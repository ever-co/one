//! What a round of runs does to a check (spec 037 / H16 decision 29): the majority of the
//! vantage points that answered decides the round (one with none answering decides nothing), `failures` counts failed rounds in a row, and the check is
//! `down` once they reach its `failure_threshold`. Going down opens an incident and emits
//! `uptime.down`; the first passing round closes it and emits `uptime.up`. A check's first
//! passing round takes it from `unknown` to `up` quietly.

use ever_one_core::{PendingEvent, WorkspaceId};
use serde_json::{Value, json};
use sqlx::PgConnection;
use time::OffsetDateTime;

use super::check::Check;
use super::probe::{Answer, Outcome};

/// A round's result over its vantage points (each with its answer).
#[derive(Debug, Clone)]
pub struct Round {
    /// Each vantage point's answer.
    pub at: Vec<(String, Answer)>,
}

impl Round {
    /// A round at one vantage point.
    #[must_use]
    pub fn one(vantage: &str, outcome: Outcome) -> Self {
        Self {
            at: vec![(vantage.to_owned(), Answer::Ran(outcome))],
        }
    }

    fn ran(&self) -> impl Iterator<Item = (&String, &Outcome)> {
        self.at.iter().filter_map(|(v, a)| match a {
            Answer::Ran(o) => Some((v, o)),
            Answer::Silent(_) => None,
        })
    }

    /// Whether any vantage point answered: a round none answered decides nothing.
    #[must_use]
    pub fn decided(&self) -> bool {
        self.ran().next().is_some()
    }

    /// Whether the round passed: more than half of the vantage points that answered passed.
    #[must_use]
    pub fn passed(&self) -> bool {
        let (ok, all) = self.ran().fold((0, 0), |(ok, all), (_, o)| {
            (ok + usize::from(o.ok), all + 1)
        });
        ok * 2 > all
    }

    /// The first failure's reason (the incident's cause).
    #[must_use]
    pub fn cause(&self) -> String {
        self.ran()
            .find_map(|(vantage, o)| o.error.as_ref().map(|e| format!("{vantage}: {e}")))
            .unwrap_or_else(|| "the check failed".into())
    }

    /// The round as stored on the check.
    #[must_use]
    pub fn to_value(&self, at: OffsetDateTime) -> Value {
        let vantages: serde_json::Map<String, Value> = self
            .at
            .iter()
            .map(|(v, a)| {
                let value = match a {
                    Answer::Ran(o) => serde_json::to_value(o).unwrap_or_default(),
                    Answer::Silent(why) => json!({ "silent": why }),
                };
                (v.clone(), value)
            })
            .collect();
        json!({
            "at": at.unix_timestamp(),
            "ok": self.decided().then(|| self.passed()),
            "vantages": vantages,
        })
    }
}

/// The state a check goes to after a round, and how many failed rounds in a row it has then.
#[must_use]
pub fn next(state: &str, failures: u32, threshold: u32, passed: bool) -> (&'static str, u32) {
    if passed {
        return ("up", 0);
    }
    let failures = failures.saturating_add(1);
    if failures >= threshold.max(1) || state == "down" {
        ("down", failures)
    } else if state == "up" {
        ("up", failures)
    } else {
        ("unknown", failures)
    }
}

/// The fields an uptime event carries (the topic's allow-list and H17's).
pub(crate) const FIELDS: &[&str] = &[
    "workspace_id",
    "check_id",
    "check",
    "kind",
    "target",
    "state",
    "cause",
    "incident_id",
    "project",
    "resource",
    "summary",
    "environment_kind",
];

fn event(check: &Check, state: &str, cause: Option<&str>, incident: &str) -> PendingEvent {
    let summary = match state {
        "down" => format!("{} is down: {}", check.name, cause.unwrap_or("it failed")),
        _ => format!("{} is up again", check.name),
    };
    let mut data = json!({
        "workspace_id": check.workspace,
        "check_id": check.id,
        "check": check.name,
        "kind": check.kind.name(),
        "target": check.kind.target(),
        "state": state,
        "incident_id": incident,
        "summary": summary,
    });
    if let Some(cause) = cause {
        data["cause"] = Value::from(cause);
    }
    if let Some(project) = &check.project {
        data["project"] = Value::from(project.as_str());
    }
    if let Some(resource) = &check.resource {
        data["resource"] = Value::from(resource.as_str());
    }
    if check.auto {
        data["environment_kind"] = Value::from("production");
    }
    PendingEvent::new(
        format!("observe:{}", check.workspace),
        format!("uptime.{state}"),
        data,
    )
}

/// Writes `round` to `check` at `now` through `conn` (the caller's transaction): its state,
/// failures and last result, and an incident when it went down or came back up. The events to
/// append with it.
///
/// # Errors
/// The database's failures.
pub async fn record(
    conn: &mut PgConnection,
    check: &Check,
    round: &Round,
    now: OffsetDateTime,
) -> Result<Vec<PendingEvent>, ever_one_core::OneError> {
    if !round.decided() {
        // No vantage point answered: the state and the failures stay.
        sqlx::query(
            "UPDATE p_observe.uptime_checks SET last_run_at = $2, last_result = $3 WHERE id = $1",
        )
        .bind(&check.id)
        .bind(now)
        .bind(round.to_value(now))
        .execute(&mut *conn)
        .await
        .map_err(crate::pg)?;
        return Ok(Vec::new());
    }
    let passed = round.passed();
    let (state, failures) = next(
        &check.state,
        check.failures,
        check.failure_threshold,
        passed,
    );
    let mut events = Vec::new();
    if state == "down" && check.state != "down" {
        let id = format!("upi_{}", ulid::Ulid::new().to_string().to_lowercase());
        let cause = round.cause();
        sqlx::query(
            "INSERT INTO p_observe.uptime_incidents (id, workspace_id, check_id, started_at, cause)
             VALUES ($1, $2, $3, $4, $5) ON CONFLICT DO NOTHING",
        )
        .bind(&id)
        .bind(&check.workspace)
        .bind(&check.id)
        .bind(now)
        .bind(&cause)
        .execute(&mut *conn)
        .await
        .map_err(crate::pg)?;
        events.push(event(check, "down", Some(&cause), &id));
    } else if state == "up" && check.state == "down" {
        let closed: Option<String> = sqlx::query_scalar(
            "UPDATE p_observe.uptime_incidents SET ended_at = $2
              WHERE check_id = $1 AND ended_at IS NULL RETURNING id",
        )
        .bind(&check.id)
        .bind(now)
        .fetch_optional(&mut *conn)
        .await
        .map_err(crate::pg)?;
        events.push(event(
            check,
            "up",
            None,
            closed.as_deref().unwrap_or_default(),
        ));
    }
    sqlx::query(
        "UPDATE p_observe.uptime_checks
            SET state = $2, failures = $3, last_run_at = $4, last_result = $5
          WHERE id = $1",
    )
    .bind(&check.id)
    .bind(state)
    .bind(i32::try_from(failures).unwrap_or(i32::MAX))
    .bind(now)
    .bind(round.to_value(now))
    .execute(&mut *conn)
    .await
    .map_err(crate::pg)?;
    Ok(events)
}

/// The share of `[from, to)` a check was up, in percent, given its incidents in that window
/// (each `(started_at, ended_at)`, an open one running to `to`); `None` for an empty window.
#[must_use]
pub fn uptime(
    incidents: &[(OffsetDateTime, Option<OffsetDateTime>)],
    from: OffsetDateTime,
    to: OffsetDateTime,
) -> Option<f64> {
    if to <= from {
        return None;
    }
    let mut down = time::Duration::ZERO;
    for (start, end) in incidents {
        let start = (*start).max(from);
        let end = end.unwrap_or(to).min(to);
        if end > start {
            down += end - start;
        }
    }
    let span = (to - from).as_seconds_f64();
    Some(((1.0 - down.as_seconds_f64() / span) * 100.0).clamp(0.0, 100.0))
}

/// The 24-hour, 30-day and 90-day uptime of each of `workspace`'s checks at `now`, each window
/// cut at the check's making: `{ check_id: { "24h", "30d", "90d" } }`.
///
/// # Errors
/// The database's failures.
pub async fn uptimes(
    pool: &sqlx::PgPool,
    workspace: WorkspaceId,
    now: OffsetDateTime,
) -> Result<serde_json::Map<String, Value>, ever_one_core::OneError> {
    use sqlx::Row;
    let checks =
        sqlx::query("SELECT id, created_at FROM p_observe.uptime_checks WHERE workspace_id = $1")
            .bind(workspace.to_string())
            .fetch_all(pool)
            .await
            .map_err(crate::pg)?;
    let incidents = sqlx::query(
        "SELECT check_id, started_at, ended_at FROM p_observe.uptime_incidents
          WHERE workspace_id = $1 AND (ended_at IS NULL OR ended_at > $2)",
    )
    .bind(workspace.to_string())
    .bind(now - time::Duration::days(90))
    .fetch_all(pool)
    .await
    .map_err(crate::pg)?;
    let mut by_check: std::collections::HashMap<
        String,
        Vec<(OffsetDateTime, Option<OffsetDateTime>)>,
    > = std::collections::HashMap::new();
    for r in &incidents {
        let id: String = r.try_get("check_id").map_err(crate::pg)?;
        by_check.entry(id).or_default().push((
            r.try_get("started_at").map_err(crate::pg)?,
            r.try_get("ended_at").map_err(crate::pg)?,
        ));
    }
    let mut out = serde_json::Map::new();
    for r in &checks {
        let id: String = r.try_get("id").map_err(crate::pg)?;
        let made: OffsetDateTime = r.try_get("created_at").map_err(crate::pg)?;
        let list = by_check.get(&id).map(Vec::as_slice).unwrap_or_default();
        let window = |d: time::Duration| uptime(list, (now - d).max(made), now);
        out.insert(
            id,
            json!({
                "24h": window(time::Duration::hours(24)),
                "30d": window(time::Duration::days(30)),
                "90d": window(time::Duration::days(90)),
            }),
        );
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use time::macros::datetime;

    use super::{Answer, Outcome, Round, next, uptime};

    fn round(oks: &[bool]) -> Round {
        Round {
            at: oks
                .iter()
                .enumerate()
                .map(|(i, ok)| {
                    (
                        format!("v{i}"),
                        Answer::Ran(Outcome {
                            ok: *ok,
                            error: (!ok).then(|| "refused".into()),
                            ..Outcome::default()
                        }),
                    )
                })
                .collect(),
        }
    }

    #[test]
    fn the_majority_of_those_that_answered_decides_a_round() {
        assert!(round(&[true]).passed());
        assert!(!round(&[false]).passed());
        assert!(round(&[true, true, false]).passed());
        assert!(!round(&[true, false]).passed(), "a tie is no majority");
        assert!(!round(&[true, false, false]).passed());
        assert_eq!(round(&[true, false]).cause(), "v1: refused");
        // A silent vantage point does not vote.
        let mut quiet = round(&[true]);
        quiet
            .at
            .push(("tgt_b".into(), Answer::Silent("offline".into())));
        quiet
            .at
            .push(("tgt_c".into(), Answer::Silent("offline".into())));
        assert!(quiet.decided() && quiet.passed());
        let none = Round {
            at: vec![("tgt_b".into(), Answer::Silent("offline".into()))],
        };
        assert!(!none.decided());
        assert_eq!(
            none.to_value(time::OffsetDateTime::UNIX_EPOCH)["ok"],
            serde_json::Value::Null
        );
    }

    #[test]
    fn a_check_is_down_after_its_threshold_and_up_at_once() {
        assert_eq!(next("unknown", 0, 2, true), ("up", 0));
        assert_eq!(next("unknown", 0, 2, false), ("unknown", 1));
        assert_eq!(next("up", 0, 2, false), ("up", 1));
        assert_eq!(next("up", 1, 2, false), ("down", 2));
        assert_eq!(next("down", 2, 2, false), ("down", 3));
        assert_eq!(next("down", 5, 2, true), ("up", 0));
        assert_eq!(next("up", 0, 1, false), ("down", 1));
    }

    #[test]
    fn uptime_is_the_share_of_the_window_without_an_incident() {
        let from = datetime!(2026-12-01 00:00 UTC);
        let to = datetime!(2026-12-02 00:00 UTC);
        assert_eq!(uptime(&[], from, to), Some(100.0));
        let six_hours = [(
            datetime!(2026-12-01 06:00 UTC),
            Some(datetime!(2026-12-01 12:00 UTC)),
        )];
        assert_eq!(uptime(&six_hours, from, to), Some(75.0));
        // An open incident runs to the window's end; one before the window counts from its start.
        let open = [(datetime!(2026-11-30 12:00 UTC), None)];
        assert_eq!(uptime(&open, from, to), Some(0.0));
        assert_eq!(uptime(&[], to, from), None);
    }
}
