//! Spec 037 / H16 (A-H16-9 for `pg`): the `pg` metrics store passes the metrics contract's
//! conformance suite on the assembled app's migrated schema.

use ever_one_plugin_observe::PgStore;
use serde_json::json;

/// An hour's minutes are summed into one hourly row (the count-weighted mean, the lowest, the
/// highest, the last minute's last), a read before the minute horizon uses hours, and minutes past
/// their retention go.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_hour_sums_its_minutes_and_old_minutes_go() {
    use std::collections::BTreeMap;

    use ever_one_core::WorkspaceId;
    use ever_one_metrics_api::{
        Agg, Aggregate, MetricBatch, MetricQuery, MetricSample, MetricsStore as _, Unlimited,
    };
    use ever_one_plugin_observe::rollup::{Retention, prune, roll_up};
    use time::{Duration, OffsetDateTime};

    let Some(app) = super::app_with("http://localhost:8970", json!({})).await else {
        return;
    };
    let pool = app.inspect().clone();
    let store = PgStore::new(pool.clone());
    let ws = WorkspaceId::new();
    let now = OffsetDateTime::now_utc().replace_nanosecond(0).unwrap();
    let hour = (now - Duration::hours(3))
        .replace_minute(0)
        .unwrap()
        .replace_second(0)
        .unwrap();
    let sample = |avg: f64, min: f64, max: f64, count: u16| MetricSample {
        workspace: ws,
        name: "node_load1".into(),
        labels: BTreeMap::new(),
        value: Aggregate {
            avg,
            min,
            max,
            last: avg,
            count,
        },
    };
    for (minute, s) in [
        (0, sample(1.0, 0.5, 2.0, 6)),
        (30, sample(4.0, 3.0, 9.0, 2)),
    ] {
        let batch = MetricBatch {
            node: None,
            at: hour + Duration::minutes(minute),
            samples: vec![s],
        };
        store.write(&batch, &Unlimited).await.unwrap();
    }
    assert!(roll_up(&pool, now).await.unwrap() >= 1);
    let (avg, min, max, last, count): (f64, f64, f64, f64, i16) = sqlx::query_as(
        "SELECT h.avg, h.min, h.max, h.last, h.count FROM p_observe.samples_1h h
           JOIN p_observe.series s ON s.id = h.series_id
          WHERE s.workspace_id = $1 AND h.hour = $2",
    )
    .bind(ws.to_string())
    .bind(hour)
    .fetch_one(&pool)
    .await
    .unwrap();
    // (1 × 6 + 4 × 2) / 8
    assert_eq!((avg, min, max, last, count), (1.75, 0.5, 9.0, 4.0, 8));

    // A store that keeps minutes for a day still reads the range (minutes inside the horizon).
    let short = PgStore::with_retention(
        pool.clone(),
        Retention {
            minute_retention_days: 1,
            hour_retention_days: 400,
        },
    );
    let query = |from: OffsetDateTime| MetricQuery {
        workspace: ws,
        series: "node_load1".into(),
        matchers: Vec::new(),
        from,
        to: now,
        step: Some(3_600),
        agg: Agg::Avg,
        group_by: Vec::new(),
    };
    let points = short.query(&query(hour)).await.unwrap();
    assert!(!points.series.is_empty(), "{points:?}");
    // The other tests share this database and write minutes of the last half hour: prune only up
    // to just past this test's minutes (hours old), so a concurrent test keeps its own.
    let gone = prune(
        &pool,
        Retention {
            minute_retention_days: 1,
            hour_retention_days: 400,
        },
        hour + Duration::minutes(31) + Duration::days(1),
    )
    .await
    .unwrap();
    assert!(gone >= 2, "the two minutes are past a day's retention");
    let minutes: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM p_observe.samples_1m m JOIN p_observe.series s ON s.id = m.series_id
          WHERE s.workspace_id = $1",
    )
    .bind(ws.to_string())
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(minutes, 0);
}

// The scenarios live in a module of their own: the e2e helpers by their full path.
ever_one_metrics_api::metrics_store_conformance!(async {
    crate::e2e::app_with("http://localhost:8970", json!({}))
        .await
        .map(|app| (PgStore::new(app.inspect().clone()), app))
});
