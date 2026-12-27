//! The closed series catalogue (spec 037 decision 13): every series the platform collects, its
//! unit, its kind and the labels it may carry. A sample of a series that is not listed, or with a
//! label its series does not allow, is refused by every store. The one open family is an app's
//! own metrics (decision 16), named `app_…`.
//!
//! Every series may carry the **scope labels** (where it was measured: workspace, project,
//! environment, resource, process, replica, node, target, release) and its own dimension labels
//! (`mount`, `iface`, `q`, `status_class`, `location`, `host`). Specs that add series do so here,
//! additively (H17, H38, H40 and H43 name theirs).

use std::collections::BTreeMap;

use serde::Serialize;

/// What a value measures.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Unit {
    /// 0–100.
    Percent,
    /// CPU cores.
    Cores,
    /// Bytes.
    Bytes,
    /// Bytes per second.
    BytesPerSecond,
    /// Events per second.
    PerSecond,
    /// Milliseconds.
    Milliseconds,
    /// Seconds.
    Seconds,
    /// 0–1.
    Ratio,
    /// A count of things.
    Count,
    /// The load average.
    Load,
    /// 0 or 1.
    Boolean,
}

/// How a value behaves over time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    /// A level at a moment (memory used).
    Gauge,
    /// A total that only grows, until its process restarts (OOM kills).
    Counter,
    /// A per-second rate the collector computed over its interval (bytes read per second).
    Rate,
}

/// One series of the catalogue.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct SeriesDef {
    /// Its name (`proc_cpu_percent`).
    pub name: &'static str,
    /// Its unit.
    pub unit: Unit,
    /// Its kind.
    pub kind: Kind,
    /// Its own dimension labels, beyond the scope labels.
    pub labels: &'static [&'static str],
    /// What it is, for a person.
    pub help: &'static str,
}

/// Where a sample was measured: every series may carry these.
pub const SCOPE_LABELS: &[&str] = &[
    "workspace",
    "project",
    "environment",
    "resource",
    "process",
    "replica",
    "node",
    "target",
    "release",
];

/// Every label of the catalogue: the scope labels and the series' own dimensions.
pub const LABELS: &[&str] = &[
    "workspace",
    "project",
    "environment",
    "resource",
    "process",
    "replica",
    "node",
    "target",
    "release",
    "mount",
    "iface",
    "location",
    "q",
    "status_class",
    "host",
];

/// The prefix of an app's own series (decision 16): open names, scraped from the app.
pub const APP_PREFIX: &str = "app_";

/// At most this many labels on an app's own series, scope labels included.
pub const APP_MAX_LABELS: usize = 16;

const fn def(
    name: &'static str,
    unit: Unit,
    kind: Kind,
    labels: &'static [&'static str],
    help: &'static str,
) -> SeriesDef {
    SeriesDef {
        name,
        unit,
        kind,
        labels,
        help,
    }
}

use Kind::{Counter, Gauge, Rate};
use Unit::{
    Boolean, Bytes, BytesPerSecond, Cores, Count, Load, Milliseconds, PerSecond, Percent, Ratio,
    Seconds,
};

/// The catalogue (decision 13).
pub const SERIES: &[SeriesDef] = &[
    // ── node ──
    def(
        "node_cpu_percent",
        Percent,
        Gauge,
        &[],
        "CPU busy across the node's cores",
    ),
    def("node_load1", Load, Gauge, &[], "1-minute load average"),
    def("node_memory_used_bytes", Bytes, Gauge, &[], "Memory in use"),
    def(
        "node_memory_total_bytes",
        Bytes,
        Gauge,
        &[],
        "Memory installed",
    ),
    def("node_swap_used_bytes", Bytes, Gauge, &[], "Swap in use"),
    def(
        "node_disk_used_bytes",
        Bytes,
        Gauge,
        &["mount"],
        "Disk space used, per mount",
    ),
    def(
        "node_disk_total_bytes",
        Bytes,
        Gauge,
        &["mount"],
        "Disk space, per mount",
    ),
    def(
        "node_disk_read_bytes_rate",
        BytesPerSecond,
        Rate,
        &[],
        "Disk reads",
    ),
    def(
        "node_disk_write_bytes_rate",
        BytesPerSecond,
        Rate,
        &[],
        "Disk writes",
    ),
    def(
        "node_net_rx_bytes_rate",
        BytesPerSecond,
        Rate,
        &["iface"],
        "Network received, per interface",
    ),
    def(
        "node_net_tx_bytes_rate",
        BytesPerSecond,
        Rate,
        &["iface"],
        "Network sent, per interface",
    ),
    def(
        "node_pressure_cpu",
        Percent,
        Gauge,
        &[],
        "CPU pressure (share of time some task waited)",
    ),
    def(
        "node_pressure_memory",
        Percent,
        Gauge,
        &[],
        "Memory pressure",
    ),
    def("node_pressure_io", Percent, Gauge, &[], "I/O pressure"),
    // ── a process's replica ──
    def(
        "proc_cpu_percent",
        Percent,
        Gauge,
        &[],
        "CPU used, of the replica's limit",
    ),
    def("proc_cpu_cores", Cores, Gauge, &[], "CPU used, in cores"),
    def(
        "proc_cpu_throttled_percent",
        Percent,
        Gauge,
        &[],
        "Time the replica was throttled",
    ),
    def("proc_memory_bytes", Bytes, Gauge, &[], "Memory in use"),
    def("proc_memory_limit_bytes", Bytes, Gauge, &[], "Memory limit"),
    def(
        "proc_oom_kills_total",
        Count,
        Counter,
        &[],
        "Out-of-memory kills",
    ),
    def("proc_restarts_total", Count, Counter, &[], "Restarts"),
    def(
        "proc_net_rx_bytes_rate",
        BytesPerSecond,
        Rate,
        &[],
        "Network received",
    ),
    def(
        "proc_net_tx_bytes_rate",
        BytesPerSecond,
        Rate,
        &[],
        "Network sent",
    ),
    def(
        "proc_disk_read_bytes_rate",
        BytesPerSecond,
        Rate,
        &[],
        "Disk reads",
    ),
    def(
        "proc_disk_write_bytes_rate",
        BytesPerSecond,
        Rate,
        &[],
        "Disk writes",
    ),
    def("proc_pids", Count, Gauge, &[], "Processes and threads"),
    // ── volumes (H13) ──
    def("volume_used_bytes", Bytes, Gauge, &[], "Volume space used"),
    def("volume_total_bytes", Bytes, Gauge, &[], "Volume size"),
    // ── edge (H06) ──
    def(
        "edge_requests_rate",
        PerSecond,
        Rate,
        &["host", "status_class"],
        "Requests, per host and status class",
    ),
    def(
        "edge_latency_ms",
        Milliseconds,
        Gauge,
        &["host", "q"],
        "Response time, per host and quantile",
    ),
    def(
        "edge_bytes_out_rate",
        BytesPerSecond,
        Rate,
        &["host"],
        "Bytes sent to clients",
    ),
    def(
        "edge_upstream_errors_rate",
        PerSecond,
        Rate,
        &["host"],
        "Requests the upstream failed",
    ),
    // ── databases (H14) ──
    def("db_connections", Count, Gauge, &[], "Open connections"),
    def("db_connections_max", Count, Gauge, &[], "Connection limit"),
    def(
        "db_cache_hit_ratio",
        Ratio,
        Gauge,
        &[],
        "Reads served from cache",
    ),
    def("db_tps", PerSecond, Rate, &[], "Transactions per second"),
    def("db_size_bytes", Bytes, Gauge, &[], "Database size"),
    def(
        "db_replication_lag_seconds",
        Seconds,
        Gauge,
        &[],
        "Replica lag",
    ),
    def("db_deadlocks_total", Count, Counter, &[], "Deadlocks"),
    def(
        "kv_memory_bytes",
        Bytes,
        Gauge,
        &[],
        "Key-value store memory",
    ),
    def("kv_ops_rate", PerSecond, Rate, &[], "Key-value operations"),
    def(
        "kv_hit_ratio",
        Ratio,
        Gauge,
        &[],
        "Key-value reads that hit",
    ),
    def(
        "kv_evictions_rate",
        PerSecond,
        Rate,
        &[],
        "Key-value evictions",
    ),
    // ── uptime checks ──
    def(
        "uptime_up",
        Boolean,
        Gauge,
        &["location"],
        "The check passed, per vantage point",
    ),
    def(
        "uptime_latency_ms",
        Milliseconds,
        Gauge,
        &["location"],
        "The check's response time",
    ),
    // ── the platform's own ──
    def(
        "observe_series_dropped_total",
        Count,
        Counter,
        &[],
        "New series dropped over the quota",
    ),
];

/// The catalogue's series of `name`.
#[must_use]
pub fn series(name: &str) -> Option<&'static SeriesDef> {
    SERIES.iter().find(|s| s.name == name)
}

/// Whether `name` is an app's own series (decision 16): `app_` and a Prometheus metric name.
#[must_use]
pub fn is_app_series(name: &str) -> bool {
    name.strip_prefix(APP_PREFIX).is_some_and(|rest| {
        !rest.is_empty()
            && name.len() <= 200
            && name
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
    })
}

/// A label name an app's series may use: a Prometheus label name, not reserved (`__…`).
fn app_label(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 100
        && !name.starts_with("__")
        && name.as_bytes()[0].is_ascii_alphabetic()
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

/// Why a sample is refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    /// The series is not in the catalogue.
    UnknownSeries(String),
    /// The series does not allow the label.
    UnknownLabel {
        /// The series.
        series: String,
        /// The label.
        label: String,
    },
    /// A label value is empty or longer than 256 bytes.
    BadValue {
        /// The label.
        label: String,
    },
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnknownSeries(name) => {
                write!(f, "unknown-series: `{name}` is not in the catalogue")
            }
            Self::UnknownLabel { series, label } => {
                write!(f, "unknown-label: `{series}` has no label `{label}`")
            }
            Self::BadValue { label } => {
                write!(
                    f,
                    "bad-label-value: `{label}` is empty or longer than 256 bytes"
                )
            }
        }
    }
}

/// Whether a sample of `name` with `labels` may be stored.
///
/// # Errors
/// The first reason it may not.
pub fn check(name: &str, labels: &BTreeMap<String, String>) -> Result<(), Refusal> {
    for (label, value) in labels {
        if value.is_empty() || value.len() > 256 {
            return Err(Refusal::BadValue {
                label: label.clone(),
            });
        }
    }
    if let Some(def) = series(name) {
        if let Some(label) = labels
            .keys()
            .find(|l| !SCOPE_LABELS.contains(&l.as_str()) && !def.labels.contains(&l.as_str()))
        {
            return Err(Refusal::UnknownLabel {
                series: name.to_owned(),
                label: label.clone(),
            });
        }
        return Ok(());
    }
    if is_app_series(name) {
        if labels.len() > APP_MAX_LABELS {
            return Err(Refusal::UnknownLabel {
                series: name.to_owned(),
                label: "(too many labels)".to_owned(),
            });
        }
        if let Some(label) = labels.keys().find(|l| !app_label(l)) {
            return Err(Refusal::UnknownLabel {
                series: name.to_owned(),
                label: label.clone(),
            });
        }
        return Ok(());
    }
    Err(Refusal::UnknownSeries(name.to_owned()))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::{LABELS, Refusal, SCOPE_LABELS, SERIES, check, is_app_series, series};

    fn labels(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect()
    }

    #[test]
    fn the_catalogue_is_consistent() {
        let mut names: Vec<&str> = SERIES.iter().map(|s| s.name).collect();
        let count = names.len();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), count, "a name twice");
        for s in SERIES {
            assert!(
                s.name
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_'),
                "{}",
                s.name
            );
            assert!(
                !s.name.starts_with("app_"),
                "{} is in the app family",
                s.name
            );
            for label in s.labels {
                assert!(LABELS.contains(label), "{}: {label}", s.name);
                assert!(
                    !SCOPE_LABELS.contains(label),
                    "{}: {label} is a scope label",
                    s.name
                );
            }
            let counter = s.name.ends_with("_total");
            assert_eq!(counter, s.kind == super::Kind::Counter, "{}", s.name);
        }
        for label in SCOPE_LABELS {
            assert!(LABELS.contains(label), "{label}");
        }
    }

    #[test]
    fn the_spec_names_every_family() {
        for name in [
            "node_cpu_percent",
            "node_disk_used_bytes",
            "node_net_rx_bytes_rate",
            "node_pressure_io",
            "proc_cpu_percent",
            "proc_oom_kills_total",
            "proc_pids",
            "volume_used_bytes",
            "edge_requests_rate",
            "edge_latency_ms",
            "db_cache_hit_ratio",
            "db_replication_lag_seconds",
            "kv_evictions_rate",
            "uptime_up",
            "uptime_latency_ms",
        ] {
            assert!(series(name).is_some(), "{name}");
        }
    }

    #[test]
    fn samples_keep_to_their_series_labels() {
        let scope = labels(&[("workspace", "ws"), ("resource", "res_1"), ("replica", "0")]);
        assert_eq!(check("proc_cpu_percent", &scope), Ok(()));
        let mounted = labels(&[("node", "srv_1"), ("mount", "/")]);
        assert_eq!(check("node_disk_used_bytes", &mounted), Ok(()));
        assert_eq!(
            check("node_cpu_percent", &mounted),
            Err(Refusal::UnknownLabel {
                series: "node_cpu_percent".into(),
                label: "mount".into()
            })
        );
        assert_eq!(
            check("cpu", &scope),
            Err(Refusal::UnknownSeries("cpu".into()))
        );
        assert_eq!(
            check("proc_pids", &labels(&[("resource", "")])),
            Err(Refusal::BadValue {
                label: "resource".into()
            })
        );
    }

    #[test]
    fn an_apps_series_is_open_but_bounded() {
        assert!(is_app_series("app_http_requests_total"));
        assert!(!is_app_series("app_"));
        assert!(!is_app_series("app_Http"));
        assert!(!is_app_series("http_requests_total"));
        assert_eq!(
            check(
                "app_jobs_queued",
                &labels(&[("queue", "mail"), ("resource", "res_1")])
            ),
            Ok(())
        );
        assert!(check("app_jobs_queued", &labels(&[("__name__", "x")])).is_err());
        let many: BTreeMap<String, String> =
            (0..17).map(|i| (format!("l{i}"), "v".to_owned())).collect();
        assert!(check("app_jobs_queued", &many).is_err());
    }
}
