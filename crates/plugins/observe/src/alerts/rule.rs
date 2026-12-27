//! An alert rule (spec 037 / H16 decision 25): where it looks (its scope), what it computes (its
//! kind and expression), how long before it fires and resolves, its severity, the labels H17
//! routes it by, and its summary.
//!
//! Kinds evaluated so far: `metric` (`agg(series{matchers}) op threshold` over a window, or the
//! series as a percentage of another, `node_disk_used_bytes` of `node_disk_total_bytes`),
//! `absence` (a series, or one group of it, without a minute for the window) and `log`
//! (`count(q) op threshold` over a window of at most an hour, counted by the `logs` plugin
//! through the `LogCounts` slot) and `uptime` (an uptime check, or every check in the rule's
//! scope, `down`).

use std::collections::BTreeMap;

use ever_one_logs_api::count::{MAX_WINDOW_S, check_by};
use ever_one_metrics_api::{Agg, Matcher, catalogue};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// The most rules a workspace keeps (the largest plan's quota until H24 sets them per plan).
pub const MAX_RULES: i64 = 2_000;
/// The longest window, `for` and `resolve_for`: a day.
pub const MAX_SECONDS: u32 = 86_400;
/// The most labels a rule groups by.
pub const MAX_BY: usize = 6;

/// Where a rule looks: equality on the scope labels and on any other labels.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Scope {
    /// A project id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    /// An environment id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub environment: Option<String>,
    /// A resource id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resource: Option<String>,
    /// A node (server) id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node: Option<String>,
    /// A target id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    /// Other labels, by equality.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub labels: BTreeMap<String, String>,
}

impl Scope {
    /// The scope as matchers.
    #[must_use]
    pub fn matchers(&self) -> Vec<Matcher> {
        let named = [
            ("project", &self.project),
            ("environment", &self.environment),
            ("resource", &self.resource),
            ("node", &self.node),
            ("target", &self.target),
        ];
        named
            .into_iter()
            .filter_map(|(label, value)| value.as_deref().map(|v| Matcher::eq(label, v)))
            .chain(self.labels.iter().map(|(k, v)| Matcher::eq(k, v)))
            .collect()
    }

    /// The scope's own subject labels (`project`, `environment`, `resource`), for the event.
    #[must_use]
    pub fn subject(&self) -> BTreeMap<String, String> {
        [
            ("project", &self.project),
            ("environment", &self.environment),
            ("resource", &self.resource),
        ]
        .into_iter()
        .filter_map(|(k, v)| v.clone().map(|v| (k.to_owned(), v)))
        .collect()
    }
}

/// A comparison.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Op {
    /// Greater than.
    #[serde(rename = ">")]
    Gt,
    /// Greater than or equal.
    #[serde(rename = ">=")]
    Ge,
    /// Less than.
    #[serde(rename = "<")]
    Lt,
    /// Less than or equal.
    #[serde(rename = "<=")]
    Le,
}

impl Op {
    /// Whether `value op threshold`.
    #[must_use]
    pub fn holds(self, value: f64, threshold: f64) -> bool {
        match self {
            Self::Gt => value > threshold,
            Self::Ge => value >= threshold,
            Self::Lt => value < threshold,
            Self::Le => value <= threshold,
        }
    }
}

fn five_minutes() -> u32 {
    300
}

/// A `metric` rule's expression.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MetricExpr {
    /// The series.
    pub series: String,
    /// How its minutes combine over the window (and its series within a group).
    #[serde(default)]
    pub agg: Agg,
    /// More conditions on its labels.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub matchers: Vec<Matcher>,
    /// A series the value is taken as a percentage of, group by group (the same aggregate).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub percent_of: Option<String>,
    /// The comparison.
    pub op: Op,
    /// The threshold.
    pub threshold: f64,
    /// The threshold a firing alert must stop crossing to resolve (hysteresis); the threshold
    /// itself when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolve_threshold: Option<f64>,
    /// The window, in seconds (whole minutes).
    #[serde(default = "five_minutes")]
    pub window_s: u32,
    /// The labels that make one alert each.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub by: Vec<String>,
}

/// An `absence` rule's expression.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AbsenceExpr {
    /// The series.
    pub series: String,
    /// More conditions on its labels.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub matchers: Vec<Matcher>,
    /// How long without a minute.
    #[serde(default = "five_minutes")]
    pub window_s: u32,
    /// The labels that make one alert each: a group seen in the hour before the window and not
    /// in it fires.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub by: Vec<String>,
}

/// A `log` rule's expression: `count(q) op threshold` over a window, per group.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LogExpr {
    /// The search, in the grammar of `GET /v1/logs/lines` (fields only where a workspace keeps no
    /// bodies).
    pub q: String,
    /// The comparison.
    pub op: Op,
    /// The threshold, in lines.
    pub threshold: f64,
    /// The threshold a firing alert must stop crossing to resolve (hysteresis); the threshold
    /// itself when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolve_threshold: Option<f64>,
    /// The window, in seconds (whole minutes, at most an hour).
    #[serde(default = "five_minutes")]
    pub window_s: u32,
    /// The labels that make one alert each (`resource`, `process`, `level`, …).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub by: Vec<String>,
}

/// An `uptime` rule's expression: a check `down`, one alert per check.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UptimeExpr {
    /// The check's id; every check in the rule's scope when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub check: Option<String>,
}

/// The longest search a `log` rule keeps.
pub const MAX_QUERY: usize = 500;

/// A rule's kind and expression.
#[derive(Debug, Clone, PartialEq)]
pub enum Expr {
    /// A metric threshold.
    Metric(MetricExpr),
    /// A series missing.
    Absence(AbsenceExpr),
    /// A count of log lines.
    Log(LogExpr),
    /// An uptime check down.
    Uptime(UptimeExpr),
}

impl Expr {
    /// The kind's name.
    #[must_use]
    pub const fn kind(&self) -> &'static str {
        match self {
            Self::Metric(_) => "metric",
            Self::Absence(_) => "absence",
            Self::Log(_) => "log",
            Self::Uptime(_) => "uptime",
        }
    }

    /// The expression as stored.
    #[must_use]
    pub fn to_value(&self) -> serde_json::Value {
        match self {
            Self::Metric(e) => serde_json::to_value(e),
            Self::Absence(e) => serde_json::to_value(e),
            Self::Log(e) => serde_json::to_value(e),
            Self::Uptime(e) => serde_json::to_value(e),
        }
        .unwrap_or_default()
    }

    /// The expression of `kind` read from `expr`, checked.
    ///
    /// # Errors
    /// What is wrong with it, for the caller.
    pub fn parse(kind: &str, expr: serde_json::Value) -> Result<Self, String> {
        let parsed = match kind {
            "metric" => Self::Metric(serde_json::from_value(expr).map_err(|e| e.to_string())?),
            "absence" => Self::Absence(serde_json::from_value(expr).map_err(|e| e.to_string())?),
            "log" => Self::Log(serde_json::from_value(expr).map_err(|e| e.to_string())?),
            "uptime" => Self::Uptime(serde_json::from_value(expr).map_err(|e| e.to_string())?),
            other => return Err(format!("no rule kind {other:?}")),
        };
        parsed.check()?;
        Ok(parsed)
    }

    fn check(&self) -> Result<(), String> {
        if let Self::Log(e) = self {
            return e.check();
        }
        if let Self::Uptime(e) = self {
            return match &e.check {
                Some(id)
                    if !id.starts_with("upc_")
                        || id.len() > 64
                        || !id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') =>
                {
                    Err(format!("{id:?} is not an uptime check id"))
                }
                _ => Ok(()),
            };
        }
        let (series, matchers, by, window) = match self {
            Self::Metric(e) => {
                if !e.threshold.is_finite() || e.resolve_threshold.is_some_and(|r| !r.is_finite()) {
                    return Err("a threshold is a finite number".into());
                }
                if let Some(of) = &e.percent_of {
                    known_series(of)?;
                }
                (&e.series, &e.matchers, &e.by, e.window_s)
            }
            Self::Absence(e) => (&e.series, &e.matchers, &e.by, e.window_s),
            Self::Log(_) | Self::Uptime(_) => return Ok(()),
        };
        known_series(series)?;
        if !(60..=MAX_SECONDS).contains(&window) || !window.is_multiple_of(60) {
            return Err("`window_s` is whole minutes, 60 to 86400".into());
        }
        if by.len() > MAX_BY {
            return Err(format!("at most {MAX_BY} labels in `by`"));
        }
        let app = catalogue::is_app_series(series);
        if let Some(label) = matchers
            .iter()
            .map(|m| m.label.as_str())
            .chain(by.iter().map(String::as_str))
            .find(|l| !app && !catalogue::LABELS.contains(l))
        {
            return Err(format!("`{label}` is not a label"));
        }
        Ok(())
    }

    /// The series, matchers, window and grouping of a kind that reads a series; `None` for a
    /// `log` rule.
    #[must_use]
    pub fn parts(&self) -> Option<(&str, &[Matcher], u32, &[String])> {
        match self {
            Self::Metric(e) => Some((&e.series, &e.matchers, e.window_s, &e.by)),
            Self::Absence(e) => Some((&e.series, &e.matchers, e.window_s, &e.by)),
            Self::Log(_) | Self::Uptime(_) => None,
        }
    }
}

impl LogExpr {
    /// What is wrong with it apart from its search, which only the counter can check.
    fn check(&self) -> Result<(), String> {
        let q = self.q.trim();
        if q.is_empty() || q.len() > MAX_QUERY {
            return Err(format!("a log rule's `q` is 1 to {MAX_QUERY} characters"));
        }
        if !self.threshold.is_finite()
            || self.threshold < 0.0
            || self
                .resolve_threshold
                .is_some_and(|r| !r.is_finite() || r < 0.0)
        {
            return Err("a log rule's threshold is a count, a number of 0 or more".into());
        }
        if !(60..=MAX_WINDOW_S).contains(&self.window_s) || !self.window_s.is_multiple_of(60) {
            return Err(format!(
                "a log rule's `window_s` is whole minutes, 60 to {MAX_WINDOW_S}"
            ));
        }
        if self.by.len() > MAX_BY {
            return Err(format!("at most {MAX_BY} labels in `by`"));
        }
        check_by(&self.by)
    }
}

fn known_series(name: &str) -> Result<(), String> {
    if catalogue::series(name).is_some() || catalogue::is_app_series(name) {
        Ok(())
    } else {
        Err(format!("`{name}` is not a series"))
    }
}

/// How serious a rule is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    /// For the record.
    Info,
    /// Needs a look.
    Warning,
    /// Broken.
    Critical,
}

impl Severity {
    /// Its name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Info => "info",
            Self::Warning => "warning",
            Self::Critical => "critical",
        }
    }
}

/// The hash a label set is known by (`alert_states.labels_hash`, the ack route): the first 16
/// bytes of the SHA-256 of its canonical JSON, in hex.
#[must_use]
pub fn labels_hash(labels: &BTreeMap<String, String>) -> String {
    let text = serde_json::to_string(labels).unwrap_or_default();
    hex::encode(&Sha256::digest(text.as_bytes())[..16])
}

/// `summary` with `{value}`, `{threshold}` and `{<label>}` filled in; unknown placeholders stay.
#[must_use]
pub fn render(
    summary: &str,
    value: Option<f64>,
    threshold: Option<f64>,
    labels: &BTreeMap<String, String>,
) -> String {
    let number = |v: f64| {
        if (v - v.round()).abs() < 1e-9 {
            format!("{v:.0}")
        } else {
            format!("{v:.2}")
        }
    };
    let mut out = summary.to_owned();
    if let Some(v) = value {
        out = out.replace("{value}", &number(v));
    }
    if let Some(t) = threshold {
        out = out.replace("{threshold}", &number(t));
    }
    for (k, v) in labels {
        out = out.replace(&format!("{{{k}}}"), v);
    }
    out.chars().take(500).collect()
}

/// A default rule (decision 28): created with every workspace that has metrics, editable, and
/// disabled rather than deleted.
#[derive(Debug, Clone)]
pub struct Builtin {
    /// Its key (`alert_rules.builtin`).
    pub key: &'static str,
    /// Its name.
    pub name: &'static str,
    /// Its expression.
    pub expr: MetricExpr,
    /// `for`, in seconds.
    pub for_s: u32,
    /// Its severity.
    pub severity: Severity,
    /// Its summary.
    pub summary: &'static str,
}

fn percent(series: &str, of: Option<&str>, threshold: f64, by: &[&str]) -> MetricExpr {
    MetricExpr {
        series: series.to_owned(),
        agg: Agg::Avg,
        matchers: Vec::new(),
        percent_of: of.map(str::to_owned),
        op: Op::Gt,
        threshold,
        resolve_threshold: None,
        window_s: 300,
        by: by.iter().map(|l| (*l).to_owned()).collect(),
    }
}

/// The default rules: disk (warning and critical), memory, CPU, a process's memory against its
/// limit, a volume, and a database's connections.
#[must_use]
pub fn builtins() -> Vec<Builtin> {
    let disk = |threshold: f64, key, name, severity| Builtin {
        key,
        name,
        expr: percent(
            "node_disk_used_bytes",
            Some("node_disk_total_bytes"),
            threshold,
            &["node", "mount"],
        ),
        for_s: 300,
        severity,
        summary: "Disk {mount} on {node} is {value} % full",
    };
    vec![
        disk(
            85.0,
            "node_disk_warning",
            "Node disk above 85 %",
            Severity::Warning,
        ),
        disk(
            95.0,
            "node_disk_critical",
            "Node disk above 95 %",
            Severity::Critical,
        ),
        Builtin {
            key: "node_memory",
            name: "Node memory above 90 %",
            expr: percent(
                "node_memory_used_bytes",
                Some("node_memory_total_bytes"),
                90.0,
                &["node"],
            ),
            for_s: 600,
            severity: Severity::Warning,
            summary: "Memory on {node} is {value} % used",
        },
        Builtin {
            key: "node_cpu",
            name: "Node CPU above 90 %",
            expr: percent("node_cpu_percent", None, 90.0, &["node"]),
            for_s: 900,
            severity: Severity::Warning,
            summary: "CPU on {node} is at {value} %",
        },
        Builtin {
            key: "process_memory",
            name: "Process memory above 90 % of its limit",
            expr: percent(
                "proc_memory_bytes",
                Some("proc_memory_limit_bytes"),
                90.0,
                &["resource", "process", "replica"],
            ),
            for_s: 600,
            severity: Severity::Warning,
            summary: "{process} of {resource} uses {value} % of its memory limit",
        },
        Builtin {
            key: "volume",
            name: "Volume above 85 %",
            expr: percent(
                "volume_used_bytes",
                Some("volume_total_bytes"),
                85.0,
                &["resource"],
            ),
            for_s: 300,
            severity: Severity::Warning,
            summary: "Volume {resource} is {value} % full",
        },
        Builtin {
            key: "database_connections",
            name: "Database connections above 85 % of the limit",
            expr: percent(
                "db_connections",
                Some("db_connections_max"),
                85.0,
                &["resource"],
            ),
            for_s: 300,
            severity: Severity::Warning,
            summary: "Database {resource} uses {value} % of its connections",
        },
    ]
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn a_metric_rule_reads_with_its_defaults_and_is_checked() {
        let expr = Expr::parse(
            "metric",
            json!({ "series": "proc_cpu_percent", "op": ">", "threshold": 80 }),
        )
        .unwrap();
        let Expr::Metric(m) = &expr else {
            panic!("{expr:?}")
        };
        assert_eq!((m.agg, m.window_s, m.op), (Agg::Avg, 300, Op::Gt));
        assert_eq!(expr.to_value()["op"], ">");
        for (kind, bad, why) in [
            (
                "metric",
                json!({ "series": "cpu", "op": ">", "threshold": 1 }),
                "not a series",
            ),
            (
                "metric",
                json!({ "series": "proc_cpu_percent", "op": ">", "threshold": 1, "window_s": 90 }),
                "whole minutes",
            ),
            (
                "metric",
                json!({ "series": "proc_cpu_percent", "op": ">", "threshold": 1, "by": ["colour"] }),
                "not a label",
            ),
            (
                "metric",
                json!({ "series": "proc_cpu_percent", "op": "!", "threshold": 1 }),
                "unknown variant",
            ),
            ("log", json!({}), "missing field"),
            (
                "log",
                json!({ "q": "level:error", "op": ">", "threshold": 1, "window_s": 7200 }),
                "60 to 3600",
            ),
            (
                "log",
                json!({ "q": "level:error", "op": ">", "threshold": -1 }),
                "0 or more",
            ),
            (
                "log",
                json!({ "q": "level:error", "op": ">", "threshold": 1, "by": ["message"] }),
                "not `message`",
            ),
            (
                "log",
                json!({ "q": " ", "op": ">", "threshold": 1 }),
                "1 to 500",
            ),
            ("uptime", json!({ "check": "x" }), "not an uptime check id"),
            ("uptime", json!({ "every": true }), "unknown field"),
            ("trace", json!({}), "no rule kind"),
            ("cpu", json!({}), "no rule kind"),
        ] {
            let e = Expr::parse(kind, bad).unwrap_err();
            assert!(e.contains(why), "{e}");
        }
        let absence = Expr::parse(
            "absence",
            json!({ "series": "app_jobs_queued", "by": ["queue"], "window_s": 600 }),
        )
        .unwrap();
        assert_eq!(absence.kind(), "absence");
        assert_eq!(absence.parts().unwrap().2, 600);
        let log = Expr::parse(
            "log",
            json!({ "q": "status:5xx", "op": ">", "threshold": 10, "by": ["resource"] }),
        )
        .unwrap();
        let Expr::Log(l) = &log else {
            panic!("{log:?}")
        };
        assert_eq!((l.window_s, l.op), (300, Op::Gt));
        assert_eq!(log.kind(), "log");
        assert!(log.parts().is_none(), "a log rule reads no series");
        assert_eq!(log.to_value()["q"], "status:5xx");
    }

    #[test]
    fn a_scope_is_matchers_and_a_subject() {
        let scope: Scope = serde_json::from_value(
            json!({ "project": "prj_1", "resource": "res_1", "labels": { "mount": "/" } }),
        )
        .unwrap();
        let m: Vec<(String, String)> = scope
            .matchers()
            .into_iter()
            .map(|m| (m.label, m.value))
            .collect();
        assert_eq!(
            m,
            [
                ("project".into(), "prj_1".into()),
                ("resource".into(), "res_1".into()),
                ("mount".into(), "/".into())
            ]
        );
        assert_eq!(scope.subject().len(), 2);
    }

    #[test]
    fn ops_compare_and_summaries_fill_in() {
        assert!(Op::Gt.holds(2.0, 1.0) && !Op::Gt.holds(1.0, 1.0));
        assert!(Op::Ge.holds(1.0, 1.0) && Op::Lt.holds(0.5, 1.0) && Op::Le.holds(1.0, 1.0));
        let labels = BTreeMap::from([("node".to_owned(), "srv_1".to_owned())]);
        assert_eq!(
            render(
                "CPU on {node} is at {value} % (over {threshold}) {nope}",
                Some(91.256),
                Some(90.0),
                &labels
            ),
            "CPU on srv_1 is at 91.26 % (over 90) {nope}"
        );
        assert_eq!(labels_hash(&labels).len(), 32);
        assert_ne!(labels_hash(&labels), labels_hash(&BTreeMap::new()));
    }

    #[test]
    fn the_defaults_are_valid_rules_with_distinct_keys_and_names() {
        let all = builtins();
        assert_eq!(all.len(), 7);
        let mut keys: Vec<&str> = all.iter().map(|b| b.key).collect();
        keys.sort_unstable();
        keys.dedup();
        assert_eq!(keys.len(), 7);
        for b in &all {
            Expr::parse("metric", serde_json::to_value(&b.expr).unwrap()).unwrap();
        }
    }
}
