//! The engine's measures (decision 15), in the Prometheus text format `/metrics` serves.
//!
//! - Gauges, read from the database when scraped (every process sees every worker's programs):
//!   `one_programs_running`, `one_programs_waiting`, `one_programs_overdue`.
//! - Histograms and a counter, kept by the process whose worker runs the steps:
//!   `one_program_step_seconds{kind,label}`, `one_program_lease_delay_seconds` (due → claimed) and
//!   `one_program_leases_expired_total`. A separate `ever-one worker` has no `/metrics`; run
//!   `serve --with-worker` (or scrape the worker's host process) to see them.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use ever_one_core::OneError;
use sqlx::Row as _;

use crate::engine::Engine;
use crate::store::sql;

/// The upper bounds of the buckets, in seconds.
const BUCKETS: [f64; 14] = [
    0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 30.0, 60.0, 300.0,
];

/// A cumulative histogram.
#[derive(Default)]
pub(crate) struct Histogram {
    counts: [AtomicU64; BUCKETS.len()],
    count: AtomicU64,
    sum_micros: AtomicU64,
}

impl Histogram {
    pub(crate) fn observe(&self, value: Duration) {
        let seconds = value.as_secs_f64();
        for (bound, count) in BUCKETS.iter().zip(&self.counts) {
            if seconds <= *bound {
                count.fetch_add(1, Ordering::Relaxed);
            }
        }
        self.count.fetch_add(1, Ordering::Relaxed);
        self.sum_micros.fetch_add(
            u64::try_from(value.as_micros()).unwrap_or(u64::MAX),
            Ordering::Relaxed,
        );
    }

    fn render(&self, out: &mut String, name: &str, labels: &str) {
        let sep = if labels.is_empty() { "" } else { "," };
        for (bound, count) in BUCKETS.iter().zip(&self.counts) {
            let _ = writeln!(
                out,
                "{name}_bucket{{{labels}{sep}le=\"{bound}\"}} {}",
                count.load(Ordering::Relaxed)
            );
        }
        let total = self.count.load(Ordering::Relaxed);
        let _ = writeln!(out, "{name}_bucket{{{labels}{sep}le=\"+Inf\"}} {total}");
        let braces = if labels.is_empty() {
            String::new()
        } else {
            format!("{{{labels}}}")
        };
        #[allow(
            clippy::cast_precision_loss,
            reason = "a sum of seconds for a dashboard"
        )]
        let sum = self.sum_micros.load(Ordering::Relaxed) as f64 / 1e6;
        let _ = writeln!(out, "{name}_sum{braces} {sum}");
        let _ = writeln!(out, "{name}_count{braces} {total}");
    }
}

/// What one process measured.
#[derive(Default)]
pub(crate) struct Measures {
    steps: Mutex<BTreeMap<(String, String), std::sync::Arc<Histogram>>>,
    pub(crate) lease_delay: Histogram,
    pub(crate) leases_expired: AtomicU64,
}

impl Measures {
    pub(crate) fn step(&self, kind: &str, label: &str, took: Duration) {
        let histogram = self
            .steps
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entry((kind.to_owned(), label.to_owned()))
            .or_default()
            .clone();
        histogram.observe(took);
    }
}

/// A label value, escaped for the text format.
fn escape(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
}

impl Engine {
    /// Appends the engine's measures to a `/metrics` answer.
    ///
    /// # Errors
    /// When the gauges cannot be read.
    pub async fn render_metrics(&self, out: &mut String) -> Result<(), OneError> {
        let row = sqlx::query(
            "SELECT count(*) FILTER (WHERE status = 'running') AS running,
                    count(*) FILTER (WHERE status = 'waiting') AS waiting,
                    count(*) FILTER (WHERE overdue_label IS NOT NULL) AS overdue
               FROM one_program WHERE status IN ('running', 'waiting')",
        )
        .fetch_one(self.pool())
        .await
        .map_err(sql)?;
        for (name, column) in [
            ("one_programs_running", "running"),
            ("one_programs_waiting", "waiting"),
            ("one_programs_overdue", "overdue"),
        ] {
            let value: i64 = row.try_get(column).map_err(sql)?;
            let _ = writeln!(out, "# TYPE {name} gauge");
            let _ = writeln!(out, "{name} {value}");
        }
        let measures = &self.inner.measures;
        let _ = writeln!(out, "# TYPE one_program_step_seconds histogram");
        let steps: Vec<_> = measures
            .steps
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .map(|(k, h)| (k.clone(), h.clone()))
            .collect();
        for ((kind, label), histogram) in steps {
            histogram.render(
                out,
                "one_program_step_seconds",
                &format!("kind=\"{}\",label=\"{}\"", escape(&kind), escape(&label)),
            );
        }
        let _ = writeln!(out, "# TYPE one_program_lease_delay_seconds histogram");
        measures
            .lease_delay
            .render(out, "one_program_lease_delay_seconds", "");
        let _ = writeln!(out, "# TYPE one_program_leases_expired_total counter");
        let _ = writeln!(
            out,
            "one_program_leases_expired_total {}",
            measures.leases_expired.load(Ordering::Relaxed)
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::Histogram;

    #[test]
    fn a_histogram_renders_cumulative_buckets() {
        let h = Histogram::default();
        h.observe(Duration::from_millis(3));
        h.observe(Duration::from_millis(700));
        h.observe(Duration::from_secs(400));
        let mut out = String::new();
        h.render(&mut out, "x_seconds", "kind=\"k\"");
        assert!(
            out.contains("x_seconds_bucket{kind=\"k\",le=\"0.005\"} 1"),
            "{out}"
        );
        assert!(
            out.contains("x_seconds_bucket{kind=\"k\",le=\"1\"} 2"),
            "{out}"
        );
        assert!(
            out.contains("x_seconds_bucket{kind=\"k\",le=\"+Inf\"} 3"),
            "{out}"
        );
        assert!(out.contains("x_seconds_count{kind=\"k\"} 3"), "{out}");
    }
}
