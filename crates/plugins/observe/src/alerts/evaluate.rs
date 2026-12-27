//! Evaluation (decision 26): a workspace's enabled rules read against the metrics store, each
//! (rule, label set) fed through the state machine, every shown transition an outbox event on
//! `observe:<workspace>`.
//!
//! - Rules that read the same series the same way share one store query (the window ends at the
//!   current minute, read at a 60-s step, so a minute still on its way is simply not there yet).
//! - A `metric` rule's value is its group's minutes combined by its aggregate; with `percent_of`
//!   it is that value as a percentage of the other series' in the same group.
//! - An `absence` rule fires for a group seen in the hour before its window and not in it, and,
//!   without `by`, when the series has no minute in the window at all.
//! - An `uptime` rule holds for each enabled check of its scope (or its one check) that is
//!   `down` and clears when it is `up`; a check still `unknown` reads as no data. One alert per
//!   check, labelled `check` and `check_id`.
//! - A `log` rule's value is its group's count of matching lines over the window, which ends
//!   now, through the `LogCounts` slot; without `by` a window without a match counts 0. A count
//!   that fails (no `logs` plugin, a search the workspace's bodies no longer serve) reads as no
//!   data for that rule alone, with a warning.
//! - A label set with a state row and no reading this time reads as no data.
//! - A silence matching the alert's labels (its group's, the rule's, `rule`, `rule_id` and
//!   `severity`) marks its event `silenced: true`, so H17 writes no notice; the state changes
//!   all the same. A resolution is told exactly when its firing was, whatever the silences say
//!   by then.

use std::collections::BTreeMap;

use ever_one_core::{OneError, PendingEvent, WorkspaceId};
use ever_one_logs_api::count::{CountAsk, LogCounts};
use ever_one_metrics_api::{
    Agg, Matcher, MetricQuery, MetricsStore, QueryResult, batch::minute_of, query::percentile,
};
use serde_json::{Value, json};
use sqlx::{PgConnection, PgPool, Row};
use time::{Duration, OffsetDateTime};

use super::rule::{Expr, Scope, Severity, labels_hash, render};
use super::state::{Alert, Memory, Reading, State, Timing};

/// How far before an absence rule's window a group must have been seen to be missed.
pub const LOOKBACK: Duration = Duration::hours(1);

type Labels = BTreeMap<String, String>;

/// A rule as evaluated.
#[derive(Debug, Clone)]
pub struct Rule {
    /// Its id.
    pub id: String,
    /// Its name.
    pub name: String,
    /// Its scope.
    pub scope: Scope,
    /// Its expression.
    pub expr: Expr,
    /// Its timing.
    pub timing: Timing,
    /// Its severity.
    pub severity: Severity,
    /// Its routing labels.
    pub labels: Labels,
    /// Its summary template.
    pub summary: String,
    /// Its runbook.
    pub runbook_url: Option<String>,
}

impl Rule {
    /// The rule of a stored row; `None` (with a warning) for one that no longer reads.
    #[must_use]
    pub fn from_row(r: &sqlx::postgres::PgRow) -> Option<Self> {
        let id: String = r.try_get("id").ok()?;
        let read = || -> Result<Self, String> {
            let text = |c: &str| r.try_get::<String, _>(c).map_err(|e| e.to_string());
            let json = |c: &str| r.try_get::<Value, _>(c).map_err(|e| e.to_string());
            let seconds = |c: &str| {
                r.try_get::<i32, _>(c)
                    .map(|s| Duration::seconds(i64::from(s.max(0))))
                    .map_err(|e| e.to_string())
            };
            Ok(Self {
                id: id.clone(),
                name: text("name")?,
                scope: serde_json::from_value(json("scope")?).map_err(|e| e.to_string())?,
                expr: Expr::parse(&text("kind")?, json("expr")?)?,
                timing: Timing {
                    for_: seconds("for_s")?,
                    resolve_for: seconds("resolve_for_s")?,
                },
                severity: serde_json::from_value(Value::String(text("severity")?))
                    .map_err(|e| e.to_string())?,
                labels: serde_json::from_value(json("labels")?).unwrap_or_default(),
                summary: text("summary")?,
                runbook_url: r.try_get("runbook_url").map_err(|e| e.to_string())?,
            })
        };
        read()
            .inspect_err(|e| tracing::warn!(rule = %id, error = %e, "an alert rule does not read"))
            .ok()
    }

    fn threshold(&self) -> Option<f64> {
        match &self.expr {
            Expr::Metric(m) => Some(m.threshold),
            Expr::Log(l) => Some(l.threshold),
            Expr::Absence(_) | Expr::Uptime(_) => None,
        }
    }

    /// The labels an alert of `group` is matched by silences and routed by.
    fn alert_labels(&self, group: &Labels) -> Labels {
        let mut all = self.scope.subject();
        all.extend(self.labels.clone());
        all.extend(group.clone());
        all
    }
}

/// One group's reading.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Read {
    /// What the machine is fed.
    pub reading: Reading,
    /// The value (none for absence and missing data).
    pub value: Option<f64>,
}

/// Queries shared between the rules of one evaluation.
struct Queries<'a> {
    store: &'a dyn MetricsStore,
    logs: &'a LogCounts,
    pool: &'a PgPool,
    workspace: WorkspaceId,
    now: OffsetDateTime,
    done: BTreeMap<String, QueryResult>,
}

impl Queries<'_> {
    async fn read(
        &mut self,
        series: &str,
        matchers: Vec<Matcher>,
        agg: Agg,
        by: &[String],
        span: Duration,
    ) -> Result<QueryResult, OneError> {
        let to = minute_of(self.now);
        let query = MetricQuery {
            workspace: self.workspace,
            series: series.to_owned(),
            matchers,
            from: to - span,
            to,
            step: Some(60),
            agg,
            group_by: by.to_vec(),
        };
        let key = serde_json::to_string(&query).unwrap_or_default();
        if let Some(done) = self.done.get(&key) {
            return Ok(done.clone());
        }
        let result = self.store.query(&query).await?;
        self.done.insert(key, result.clone());
        Ok(result)
    }
}

/// A group's minutes combined over the window, the way `agg` combines minutes over time.
#[must_use]
pub fn combine(agg: Agg, values: &[f64]) -> Option<f64> {
    let mut v: Vec<f64> = values.iter().copied().filter(|x| x.is_finite()).collect();
    let n = v.len();
    if n == 0 {
        return None;
    }
    Some(match agg {
        Agg::Avg | Agg::Sum => {
            #[expect(
                clippy::cast_precision_loss,
                reason = "a window holds at most 1,440 minutes"
            )]
            let mean = v.iter().sum::<f64>() / n as f64;
            mean
        }
        Agg::Min => v.iter().copied().fold(f64::INFINITY, f64::min),
        Agg::Max => v.iter().copied().fold(f64::NEG_INFINITY, f64::max),
        Agg::Last => *v.last()?,
        Agg::P95 => percentile(&mut v, 0.95),
    })
}

/// Each group's value of one series over the window.
fn values(result: &QueryResult, agg: Agg) -> BTreeMap<Labels, f64> {
    result
        .series
        .iter()
        .filter_map(|s| {
            let points: Vec<f64> = s.points.iter().map(|p| p.value).collect();
            combine(agg, &points).map(|v| (s.labels.clone(), v))
        })
        .collect()
}

/// The readings of `rule`'s groups at `queries.now`.
async fn readings(
    rule: &Rule,
    queries: &mut Queries<'_>,
) -> Result<BTreeMap<Labels, Read>, OneError> {
    if let Expr::Log(l) = &rule.expr {
        return Ok(log_readings(rule, l, queries).await);
    }
    if let Expr::Uptime(u) = &rule.expr {
        return uptime_readings(rule, u, queries).await;
    }
    let Some((series, extra, window, by)) = rule.expr.parts() else {
        return Ok(BTreeMap::new());
    };
    let window = Duration::seconds(i64::from(window));
    let mut matchers = rule.scope.matchers();
    matchers.extend(extra.iter().cloned());
    let mut out = BTreeMap::new();
    match &rule.expr {
        Expr::Metric(m) => {
            let mut found = values(
                &queries
                    .read(series, matchers.clone(), m.agg, by, window)
                    .await?,
                m.agg,
            );
            if let Some(of) = &m.percent_of {
                let whole = values(&queries.read(of, matchers, m.agg, by, window).await?, m.agg);
                found = found
                    .into_iter()
                    .filter_map(|(labels, part)| {
                        let total = *whole.get(&labels)?;
                        (total > 0.0).then(|| (labels, part / total * 100.0))
                    })
                    .collect();
            }
            let resolve = m.resolve_threshold.unwrap_or(m.threshold);
            for (labels, value) in found {
                let reading = Reading {
                    holds: m.op.holds(value, m.threshold),
                    clear: !m.op.holds(value, resolve),
                };
                out.insert(
                    labels,
                    Read {
                        reading,
                        value: Some(value),
                    },
                );
            }
        }
        Expr::Log(_) | Expr::Uptime(_) => {}
        Expr::Absence(_) => {
            let result = queries
                .read(series, matchers, Agg::Last, by, window + LOOKBACK)
                .await?;
            let since = minute_of(queries.now) - window;
            for s in &result.series {
                let missing = s.points.last().is_none_or(|p| p.at < since);
                out.insert(s.labels.clone(), absent(missing));
            }
            if by.is_empty() && out.is_empty() {
                out.insert(Labels::new(), absent(true));
            }
        }
    }
    Ok(out)
}

/// The readings of a `log` rule: each group's count over the window that ends now. A count that
/// fails reads as no data for this rule alone.
async fn log_readings(
    rule: &Rule,
    l: &super::rule::LogExpr,
    queries: &Queries<'_>,
) -> BTreeMap<Labels, Read> {
    let ask = CountAsk {
        workspace: queries.workspace,
        project: rule.scope.project.clone(),
        environment: rule.scope.environment.clone(),
        resource: rule.scope.resource.clone(),
        node: rule.scope.node.clone(),
        target: rule.scope.target.clone(),
        q: l.q.clone(),
        from: queries.now - Duration::seconds(i64::from(l.window_s)),
        to: queries.now,
        by: l.by.clone(),
    };
    let counts = match queries.logs.count(&ask).await {
        Ok(counts) => counts,
        Err(e) => {
            tracing::warn!(rule = %rule.id, error = %e, "a log rule's lines could not be counted");
            return BTreeMap::new();
        }
    };
    let resolve = l.resolve_threshold.unwrap_or(l.threshold);
    counts
        .into_iter()
        .map(|(labels, n)| {
            #[expect(
                clippy::cast_precision_loss,
                reason = "a count of an hour's lines is far below 2^52"
            )]
            let value = n as f64;
            (
                labels,
                Read {
                    reading: Reading {
                        holds: l.op.holds(value, l.threshold),
                        clear: !l.op.holds(value, resolve),
                    },
                    value: Some(value),
                },
            )
        })
        .collect()
}

/// The readings of an `uptime` rule: each enabled check of its scope that is `up` or `down`.
async fn uptime_readings(
    rule: &Rule,
    u: &super::rule::UptimeExpr,
    queries: &Queries<'_>,
) -> Result<BTreeMap<Labels, Read>, OneError> {
    let rows = sqlx::query(
        "SELECT id, name, state FROM p_observe.uptime_checks
          WHERE workspace_id = $1 AND enabled AND state IN ('up', 'down')
            AND ($2::text IS NULL OR id = $2)
            AND ($3::text IS NULL OR project_id = $3)
            AND ($4::text IS NULL OR resource_id = $4)",
    )
    .bind(queries.workspace.to_string())
    .bind(u.check.as_deref())
    .bind(rule.scope.project.as_deref())
    .bind(rule.scope.resource.as_deref())
    .fetch_all(queries.pool)
    .await
    .map_err(crate::pg)?;
    let mut out = BTreeMap::new();
    for r in rows {
        let down = r.try_get::<String, _>("state").map_err(crate::pg)? == "down";
        let labels: Labels = [
            (
                "check".to_owned(),
                r.try_get::<String, _>("name").map_err(crate::pg)?,
            ),
            (
                "check_id".to_owned(),
                r.try_get::<String, _>("id").map_err(crate::pg)?,
            ),
        ]
        .into();
        out.insert(labels, absent(down));
    }
    Ok(out)
}

const fn absent(missing: bool) -> Read {
    Read {
        reading: Reading {
            holds: missing,
            clear: !missing,
        },
        value: None,
    }
}

/// One stored alert.
struct Stored {
    labels: Labels,
    alert: Alert,
}

/// An active silence's matchers.
type Silence = Vec<Matcher>;

fn silenced(silences: &[Silence], labels: &Labels) -> bool {
    silences
        .iter()
        .any(|matchers| !matchers.is_empty() && matchers.iter().all(|m| m.matches(labels)))
}

/// What one transition says on the topic.
#[derive(Debug)]
struct Transition<'a> {
    rule: &'a Rule,
    group: &'a Labels,
    hash: &'a str,
    state: State,
    value: Option<f64>,
    silenced: bool,
}

/// The event of a transition: `alert.<state>`, marked `silenced` under a silence.
fn event(workspace: WorkspaceId, t: &Transition<'_>) -> PendingEvent {
    let labels = t.rule.alert_labels(t.group);
    let threshold = t.rule.threshold();
    let mut data = json!({
        "workspace_id": workspace.to_string(),
        "rule_id": t.rule.id,
        "rule": t.rule.name,
        "severity": t.rule.severity.as_str(),
        "state": t.state.as_str(),
        "labels": labels,
        "labels_hash": t.hash,
        "summary": render(&t.rule.summary, t.value, threshold, &labels),
    });
    if let Some(map) = data.as_object_mut() {
        for key in ["project", "environment", "resource", "node"] {
            if let Some(v) = labels.get(key) {
                map.insert(key.to_owned(), json!(v));
            }
        }
        if let Some(v) = t.value {
            map.insert("value".into(), json!((v * 100.0).round() / 100.0));
        }
        if let Some(v) = threshold {
            map.insert("threshold".into(), json!(v));
        }
        if let Some(url) = &t.rule.runbook_url {
            map.insert("runbook_url".into(), json!(url));
        }
    }
    if t.silenced
        && let Some(map) = data.as_object_mut()
    {
        map.insert("silenced".into(), json!(true));
    }
    PendingEvent::new(
        format!("observe:{workspace}"),
        format!("alert.{}", t.state.as_str()),
        data,
    )
}

/// The workspace's enabled rules.
///
/// # Errors
/// The database's failures.
pub async fn rules(pool: &PgPool, workspace: WorkspaceId) -> Result<Vec<Rule>, OneError> {
    let rows = sqlx::query(
        "SELECT * FROM p_observe.alert_rules WHERE workspace_id = $1 AND enabled
          AND kind IN ('metric', 'absence', 'log', 'uptime') ORDER BY id",
    )
    .bind(workspace.to_string())
    .fetch_all(pool)
    .await
    .map_err(crate::pg)?;
    Ok(rows.iter().filter_map(Rule::from_row).collect())
}

/// The workspace's silences active at `now`.
async fn silences(
    pool: &PgPool,
    workspace: WorkspaceId,
    now: OffsetDateTime,
) -> Result<Vec<Silence>, OneError> {
    let rows: Vec<Value> = sqlx::query_scalar(
        "SELECT matchers FROM p_observe.silences
          WHERE workspace_id = $1 AND starts_at <= $2 AND ends_at > $2",
    )
    .bind(workspace.to_string())
    .bind(now)
    .fetch_all(pool)
    .await
    .map_err(crate::pg)?;
    Ok(rows
        .into_iter()
        .filter_map(|m| serde_json::from_value(m).ok())
        .collect())
}

/// The stored alerts of `rules`, by rule and label hash.
async fn stored(
    conn: &mut PgConnection,
    rules: &[Rule],
) -> Result<BTreeMap<(String, String), Stored>, OneError> {
    let ids: Vec<&str> = rules.iter().map(|r| r.id.as_str()).collect();
    let rows = sqlx::query(
        "SELECT rule_id, labels_hash, labels, state, since, memory FROM p_observe.alert_states
          WHERE rule_id = ANY($1) FOR UPDATE",
    )
    .bind(&ids)
    .fetch_all(&mut *conn)
    .await
    .map_err(crate::pg)?;
    let mut out = BTreeMap::new();
    for r in rows {
        let rule: String = r.try_get("rule_id").map_err(crate::pg)?;
        let hash: String = r.try_get("labels_hash").map_err(crate::pg)?;
        let labels: Value = r.try_get("labels").map_err(crate::pg)?;
        let state: String = r.try_get("state").map_err(crate::pg)?;
        let memory: Value = r.try_get("memory").map_err(crate::pg)?;
        out.insert(
            (rule, hash),
            Stored {
                labels: serde_json::from_value(labels).unwrap_or_default(),
                alert: Alert {
                    state: State::parse(&state).unwrap_or_default(),
                    since: r.try_get("since").map_err(crate::pg)?,
                    memory: serde_json::from_value::<Memory>(memory).unwrap_or_default(),
                },
            },
        );
    }
    Ok(out)
}

/// Writes one alert's row.
async fn save(
    conn: &mut PgConnection,
    rule: &str,
    hash: &str,
    labels: &Labels,
    alert: &Alert,
    value: Option<f64>,
    now: OffsetDateTime,
) -> Result<(), OneError> {
    sqlx::query(
        "INSERT INTO p_observe.alert_states (rule_id, labels_hash, labels, state, since, value, memory, updated_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8)
         ON CONFLICT (rule_id, labels_hash) DO UPDATE SET state = $4, since = $5, value = $6, memory = $7,
                updated_at = $8,
                acked_by = CASE WHEN $4 IN ('firing', 'flapping') THEN alert_states.acked_by END,
                acked_at = CASE WHEN $4 IN ('firing', 'flapping') THEN alert_states.acked_at END",
    )
    .bind(rule)
    .bind(hash)
    .bind(serde_json::to_value(labels).unwrap_or_default())
    .bind(alert.state.as_str())
    .bind(alert.since.unwrap_or(now))
    .bind(value)
    .bind(serde_json::to_value(&alert.memory).unwrap_or_default())
    .bind(now)
    .execute(&mut *conn)
    .await
    .map_err(crate::pg)?;
    Ok(())
}

/// Evaluates `rules` at `now`: reads through `pool`, writes the states through `conn` (the
/// caller's transaction, which also takes the events returned).
///
/// # Errors
/// The store's and the database's failures.
pub async fn evaluate(
    pool: &PgPool,
    conn: &mut PgConnection,
    (store, logs): (&dyn MetricsStore, &LogCounts),
    workspace: WorkspaceId,
    rules: &[Rule],
    now: OffsetDateTime,
) -> Result<Vec<PendingEvent>, OneError> {
    let mut queries = Queries {
        store,
        logs,
        pool,
        workspace,
        now,
        done: BTreeMap::new(),
    };
    let mut read = Vec::with_capacity(rules.len());
    for rule in rules {
        read.push(readings(rule, &mut queries).await?);
    }
    let silences = silences(pool, workspace, now).await?;
    let mut stored = stored(conn, rules).await?;
    let mut events = Vec::new();
    for (rule, mut groups) in rules.iter().zip(read) {
        // A stored label set without a reading: no data (it stays absent for an absence rule
        // only while the lookback still sees it, then resolves).
        let ours: Vec<(String, String)> = stored
            .range((rule.id.clone(), String::new())..)
            .take_while(|((id, _), _)| *id == rule.id)
            .map(|(k, _)| k.clone())
            .collect();
        let mut rows: BTreeMap<String, (Labels, Alert, bool)> = BTreeMap::new();
        for key in ours {
            if let Some(s) = stored.remove(&key) {
                groups.entry(s.labels.clone()).or_insert(Read {
                    reading: Reading::NONE,
                    value: None,
                });
                rows.insert(key.1, (s.labels, s.alert, true));
            }
        }
        for (group, Read { reading, value }) in groups {
            let hash = labels_hash(&group);
            let (labels, mut alert, known) = rows
                .remove(&hash)
                .unwrap_or_else(|| (group.clone(), Alert::default(), false));
            if !known && !reading.holds {
                continue;
            }
            let before = alert.clone();
            let changed = alert.step(reading, rule.timing, now);
            if let Some(state) = changed {
                // A resolution is told exactly when its firing was.
                let quiet = if state == State::Resolved {
                    !alert.memory.notified
                } else {
                    silenced(&silences, &with_rule(rule, &labels))
                };
                match state {
                    State::Firing => alert.memory.notified = !quiet,
                    State::Resolved | State::Inactive => alert.memory.notified = false,
                    State::Pending | State::Flapping => {}
                }
                events.push(event(
                    workspace,
                    &Transition {
                        rule,
                        group: &labels,
                        hash: &hash,
                        state,
                        value,
                        silenced: quiet,
                    },
                ));
            }
            let active = matches!(
                alert.state,
                State::Pending | State::Firing | State::Flapping
            );
            if !known || alert != before || active {
                save(conn, &rule.id, &hash, &labels, &alert, value, now).await?;
            }
        }
    }
    Ok(events)
}

/// The labels a silence matches: the alert's, `rule`, `rule_id` and `severity`.
fn with_rule(rule: &Rule, group: &Labels) -> Labels {
    let mut labels = rule.alert_labels(group);
    labels.insert("rule".into(), rule.name.clone());
    labels.insert("rule_id".into(), rule.id.clone());
    labels.insert("severity".into(), rule.severity.as_str().into());
    labels
}

/// Ends `rule`'s alerts when it is disabled or deleted: a firing (or flapping) alert that was
/// told is told resolved; the rows go.
///
/// # Errors
/// The database's failures.
pub async fn close(
    conn: &mut PgConnection,
    rule: &Rule,
    workspace: WorkspaceId,
) -> Result<Vec<PendingEvent>, OneError> {
    let mut events = Vec::new();
    let rows = sqlx::query(
        "DELETE FROM p_observe.alert_states WHERE rule_id = $1
         RETURNING labels_hash, labels, state, memory",
    )
    .bind(&rule.id)
    .fetch_all(&mut *conn)
    .await
    .map_err(crate::pg)?;
    for r in rows {
        let state: String = r.try_get("state").map_err(crate::pg)?;
        let memory: Memory =
            serde_json::from_value(r.try_get("memory").map_err(crate::pg)?).unwrap_or_default();
        if matches!(State::parse(&state), Some(State::Firing | State::Flapping)) && memory.notified
        {
            let labels: Labels =
                serde_json::from_value(r.try_get("labels").map_err(crate::pg)?).unwrap_or_default();
            let hash: String = r.try_get("labels_hash").map_err(crate::pg)?;
            events.push(event(
                workspace,
                &Transition {
                    rule,
                    group: &labels,
                    hash: &hash,
                    state: State::Resolved,
                    value: None,
                    silenced: false,
                },
            ));
        }
    }
    Ok(events)
}

/// Each group's reading of `rule` now, without touching any state (a rule's test).
///
/// # Errors
/// The store's failures.
pub async fn test(
    (store, logs, pool): (&dyn MetricsStore, &LogCounts, &PgPool),
    workspace: WorkspaceId,
    rule: &Rule,
    now: OffsetDateTime,
) -> Result<Vec<Value>, OneError> {
    let mut queries = Queries {
        store,
        logs,
        pool,
        workspace,
        now,
        done: BTreeMap::new(),
    };
    Ok(readings(rule, &mut queries)
        .await?
        .into_iter()
        .map(|(labels, r)| {
            json!({
                "labels": labels,
                "value": r.value,
                "holds": r.reading.holds,
            })
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn minutes_combine_by_the_aggregate() {
        let v = [1.0, 4.0, f64::NAN, 2.0];
        assert_eq!(combine(Agg::Avg, &v), Some(7.0 / 3.0));
        assert_eq!(combine(Agg::Sum, &v), Some(7.0 / 3.0));
        assert_eq!(combine(Agg::Min, &v), Some(1.0));
        assert_eq!(combine(Agg::Max, &v), Some(4.0));
        assert_eq!(combine(Agg::Last, &v), Some(2.0));
        assert_eq!(combine(Agg::P95, &v), Some(4.0));
        assert_eq!(combine(Agg::Avg, &[]), None);
    }

    #[test]
    fn a_silence_needs_every_matcher() {
        let labels = Labels::from([
            ("node".to_owned(), "srv_1".to_owned()),
            ("severity".to_owned(), "warning".to_owned()),
        ]);
        let both = vec![
            Matcher::eq("node", "srv_1"),
            Matcher::eq("severity", "warning"),
        ];
        let other = vec![Matcher::eq("node", "srv_2")];
        assert!(silenced(&[both], &labels));
        assert!(!silenced(&[other], &labels));
        assert!(!silenced(&[Vec::new()], &labels));
    }
}
