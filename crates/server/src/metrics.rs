//! `GET /metrics` — Prometheus text exposition, hand-rolled to keep the dependency list short.

use std::fmt::Write as _;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use axum::extract::State;
use axum::http::{StatusCode, header};
use axum::response::IntoResponse;

use crate::app::AppState;

/// Request counters by status class.
#[derive(Debug, Clone, Default)]
pub(crate) struct Metrics {
    by_class: Arc<[AtomicU64; 5]>,
}

impl Metrics {
    pub(crate) fn record(&self, status: StatusCode) {
        let class = usize::from(status.as_u16() / 100).saturating_sub(1).min(4);
        self.by_class[class].fetch_add(1, Ordering::Relaxed);
    }
}

pub(crate) async fn render(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
) -> axum::response::Response {
    // With `ONE_METRICS_TOKEN` set, only the operator's scraper reads them (spec 007 T13).
    if !crate::app::operator(&headers) {
        return StatusCode::NOT_FOUND.into_response();
    }
    let mut out = String::new();
    let _ = writeln!(out, "# TYPE one_http_responses_total counter");
    for (i, counter) in state.metrics.by_class.iter().enumerate() {
        let _ = writeln!(
            out,
            "one_http_responses_total{{class=\"{}xx\"}} {}",
            i + 1,
            counter.load(Ordering::Relaxed)
        );
    }
    let _ = writeln!(out, "# TYPE one_realtime_topics gauge");
    let _ = writeln!(out, "one_realtime_topics {}", state.hub.topic_count());
    if let Ok(mut conn) = state.pool.acquire().await {
        if let Ok(lag) = ever_one_db::OutboxWriter::lag_seconds(&mut conn).await {
            let _ = writeln!(out, "# TYPE one_outbox_lag_seconds gauge");
            let _ = writeln!(out, "one_outbox_lag_seconds {lag}");
        }
        if let Ok(parked) = ever_one_db::parked_job_count(&mut conn).await {
            let _ = writeln!(out, "# TYPE one_jobs_parked gauge");
            let _ = writeln!(out, "one_jobs_parked {parked}");
        }
        // How long each durable consumer's next event has waited: a stalled consumer, or a
        // long-running writing transaction holding them all back. A consumer no build runs any
        // more keeps its cursor row (and so a growing lag) until an operator deletes the row.
        if let Ok(lags) = ever_one_db::consumer_lags(&mut conn).await {
            let _ = writeln!(out, "# TYPE one_consumer_lag_seconds gauge");
            for (consumer, lag) in lags {
                let _ = writeln!(
                    out,
                    "one_consumer_lag_seconds{{consumer=\"{consumer}\"}} {lag}"
                );
            }
        }
        // The events each consumer's passes moved past unhandled in the last 30 days, after
        // holding before them for another build for ONE_CONSUMER_HOLD_MAX (spec 056 decision 28a):
        // `one_consumer_passed`. A gauge, since rows older than 30 days go.
        if let Ok(passed) = crate::replica::passed_counts(&mut conn).await {
            let _ = writeln!(out, "# TYPE one_consumer_passed_held_30d gauge");
            for (consumer, count) in passed {
                let _ = writeln!(
                    out,
                    "one_consumer_passed_held_30d{{consumer=\"{consumer}\"}} {count}"
                );
            }
        }
    }
    // Durable programs (spec 023 decision 15): running, waiting and overdue programs, and this
    // process's step durations, lease delays and expired leases.
    if let Some(engine) = &state.programs
        && let Err(error) = engine.render_metrics(&mut out).await
    {
        tracing::warn!(%error, "metrics: the programs' measures");
    }
    let _ = writeln!(out, "# TYPE one_db_pool_connections gauge");
    let _ = writeln!(out, "one_db_pool_connections {}", state.pool.size());
    // Per-plugin database roles (spec 010): each plugin domain's pool, so a domain that holds
    // connections it should not is visible (`application_name` says the same in Postgres).
    if !state.domains.is_empty() {
        let _ = writeln!(
            out,
            "one_db_pool_connections{{domain=\"core\"}} {}",
            state.pool.size()
        );
        for d in state.domains.iter().filter(|d| d.taken) {
            let _ = writeln!(
                out,
                "one_db_pool_connections{{domain=\"{}\"}} {}",
                d.name,
                d.pool.size()
            );
        }
        let _ = writeln!(out, "# TYPE one_db_pool_idle gauge");
        let _ = writeln!(
            out,
            "one_db_pool_idle{{domain=\"core\"}} {}",
            state.pool.num_idle()
        );
        for d in state.domains.iter().filter(|d| d.taken) {
            let _ = writeln!(
                out,
                "one_db_pool_idle{{domain=\"{}\"}} {}",
                d.name,
                d.pool.num_idle()
            );
        }
    }
    ([(header::CONTENT_TYPE, "text/plain; version=0.0.4")], out).into_response()
}
