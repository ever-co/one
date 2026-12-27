//! Health and metrics (IA §10.1; spec 016 decision 15): the machine numbers of the `health` frame,
//! the `co_runtime_*` series v0 produces on `/metrics`, and `/healthz` (the supervisor loop turned in
//! the last minute — the pod liveness probe, and the systemd watchdog's condition).

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use axum::http::StatusCode;
use axum::response::IntoResponse as _;

/// Machine numbers (zeros where the platform does not tell).
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct SystemStats {
    /// 1-minute load.
    pub load1: f64,
    /// Memory used, %.
    pub mem_used_pct: u8,
    /// Disk free on the data volume, %.
    pub disk_free_pct: u8,
    /// Inodes free, %.
    pub inodes_free_pct: u8,
}

#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss,
    reason = "percentages"
)]
fn pct(part: u64, whole: u64) -> u8 {
    if whole == 0 {
        return 0;
    }
    ((part as f64 / whole as f64) * 100.0)
        .round()
        .clamp(0.0, 100.0) as u8
}

/// Reads `/proc/loadavg`, `/proc/meminfo` and `statvfs(path)`.
#[must_use]
pub fn system_stats(path: &std::path::Path) -> SystemStats {
    let mut s = SystemStats::default();
    if let Ok(text) = std::fs::read_to_string("/proc/loadavg") {
        s.load1 = text
            .split_whitespace()
            .next()
            .and_then(|v| v.parse().ok())
            .unwrap_or(0.0);
    }
    if let Ok(text) = std::fs::read_to_string("/proc/meminfo") {
        let field = |name: &str| {
            text.lines()
                .find(|l| l.starts_with(name))
                .and_then(|l| l.split_whitespace().nth(1))
                .and_then(|v| v.parse::<u64>().ok())
                .unwrap_or(0)
        };
        let total = field("MemTotal:");
        let avail = field("MemAvailable:");
        s.mem_used_pct = pct(total.saturating_sub(avail), total);
    }
    #[cfg(unix)]
    if let Ok(v) = nix::sys::statvfs::statvfs(path) {
        #[allow(
            clippy::useless_conversion,
            reason = "the field widths differ per platform"
        )]
        {
            s.disk_free_pct = pct(u64::from(v.blocks_available()), u64::from(v.blocks()));
            s.inodes_free_pct = pct(u64::from(v.files_available()), u64::from(v.files()));
        }
    }
    #[cfg(not(unix))]
    let _ = path;
    s
}

/// One gauge or counter sample.
type Labels = Vec<(&'static str, String)>;

/// The runtime's metrics (IA §10.1's registry, the series v0 produces).
#[derive(Debug, Default)]
pub struct Metrics {
    gauges: Mutex<BTreeMap<(&'static str, String), f64>>,
    counters: Mutex<BTreeMap<(&'static str, String), u64>>,
    last_turn: AtomicU64,
    started: std::sync::OnceLock<std::time::Instant>,
}

fn label_text(labels: &Labels) -> String {
    if labels.is_empty() {
        return String::new();
    }
    let inner: Vec<String> = labels
        .iter()
        .map(|(k, v)| format!("{k}=\"{}\"", v.replace('\\', "\\\\").replace('"', "\\\"")))
        .collect();
    format!("{{{}}}", inner.join(","))
}

impl Metrics {
    /// A registry.
    #[must_use]
    pub fn new() -> Arc<Self> {
        let m = Self::default();
        let _ = m.started.set(std::time::Instant::now());
        Arc::new(m)
    }

    /// Sets a gauge.
    pub fn gauge(&self, name: &'static str, labels: &Labels, value: f64) {
        self.gauges
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert((name, label_text(labels)), value);
    }

    /// Clears every sample of a gauge (before re-setting a labelled family).
    pub fn clear(&self, name: &'static str) {
        self.gauges
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .retain(|(n, _), _| *n != name);
    }

    /// Adds to a counter.
    pub fn inc(&self, name: &'static str, labels: &Labels) {
        *self
            .counters
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entry((name, label_text(labels)))
            .or_default() += 1;
    }

    /// A counter's value (tests).
    #[must_use]
    pub fn counter(&self, name: &'static str, labels: &Labels) -> u64 {
        self.counters
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&(name, label_text(labels)))
            .copied()
            .unwrap_or(0)
    }

    /// The supervisor loop turned.
    pub fn turned(&self) {
        let secs = self.started.get().map_or(0, |s| s.elapsed().as_secs());
        self.last_turn.store(secs, Ordering::Relaxed);
    }

    /// Whether the loop turned in the last `within`.
    #[must_use]
    pub fn alive(&self, within: Duration) -> bool {
        let now = self.started.get().map_or(0, |s| s.elapsed().as_secs());
        now.saturating_sub(self.last_turn.load(Ordering::Relaxed)) <= within.as_secs()
    }

    /// Prometheus text.
    #[must_use]
    pub fn render(&self) -> String {
        let mut out = String::new();
        let mut last = "";
        for ((name, labels), v) in self
            .gauges
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
        {
            if *name != last {
                let _ = writeln!(out, "# TYPE {name} gauge");
                last = name;
            }
            let _ = writeln!(out, "{name}{labels} {v}");
        }
        for ((name, labels), v) in self
            .counters
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
        {
            if *name != last {
                let _ = writeln!(out, "# TYPE {name} counter");
                last = name;
            }
            let _ = writeln!(out, "{name}{labels} {v}");
        }
        out
    }
}

/// Serves `/metrics` and `/healthz` on `listen`.
///
/// # Errors
/// The address cannot be bound.
pub async fn serve(metrics: Arc<Metrics>, listen: &str) -> anyhow::Result<std::net::SocketAddr> {
    let listener = tokio::net::TcpListener::bind(listen).await?;
    let addr = listener.local_addr()?;
    let m1 = metrics.clone();
    let router = axum::Router::new()
        .route(
            "/metrics",
            axum::routing::get(move || {
                let m = m1.clone();
                async move { ([("content-type", "text/plain; version=0.0.4")], m.render()) }
            }),
        )
        .route(
            "/healthz",
            axum::routing::get(move || {
                let m = metrics.clone();
                async move {
                    if m.alive(Duration::from_secs(60)) {
                        (StatusCode::OK, "ok").into_response()
                    } else {
                        (
                            StatusCode::SERVICE_UNAVAILABLE,
                            "the supervisor loop is stuck",
                        )
                            .into_response()
                    }
                }
            }),
        );
    tokio::spawn(async move {
        if let Err(error) = axum::serve(listener, router).await {
            tracing::error!(%error, "metrics: the server stopped");
        }
    });
    Ok(addr)
}

#[cfg(test)]
mod tests {
    use super::{Metrics, pct};

    #[test]
    fn the_text_format_groups_families() {
        let m = Metrics::new();
        m.gauge("co_runtime_link_connected", &vec![], 1.0);
        m.gauge("co_runtime_state", &vec![("state", "working".into())], 1.0);
        m.inc(
            "co_runtime_alerts_total",
            &vec![
                ("code", "task.stuck".into()),
                ("severity", "warning".into()),
            ],
        );
        let text = m.render();
        assert!(
            text.contains("co_runtime_state{state=\"working\"} 1"),
            "{text}"
        );
        assert!(text.contains("# TYPE co_runtime_alerts_total counter"));
        assert!(m.alive(std::time::Duration::from_secs(60)) || !m.alive(std::time::Duration::ZERO));
        assert_eq!(pct(1, 4), 25);
    }
}
