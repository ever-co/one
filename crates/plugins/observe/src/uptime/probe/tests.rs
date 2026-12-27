//! One's vantage point: what it runs in place, and what it leaves to nodes. The probe itself is
//! tested in `crates/outbound::probe`.

use serde_json::json;
use time::OffsetDateTime;

use super::{Answer, Probe};
use crate::uptime::check::{Check, Kind, Reach};

fn check(kind: &str, config: serde_json::Value) -> Check {
    Check {
        id: "upc_test".into(),
        workspace: "ws".into(),
        project: None,
        resource: None,
        name: "test".into(),
        kind: Kind::parse(kind, config, Reach::Public { loopback: true }).unwrap(),
        sealed: None,
        interval_s: 60,
        timeout_s: 5,
        failure_threshold: 2,
        vantages: vec!["one".into()],
        state: "unknown".into(),
        failures: 0,
        last_beat_at: None,
        created_at: OffsetDateTime::now_utc(),
        auto: false,
    }
}

const fn probe() -> Probe {
    Probe {
        loopback: true,
        sealer: None,
        nodes: None,
    }
}

#[tokio::test]
async fn a_heartbeat_ages_and_runs_at_one_only() {
    let now = OffsetDateTime::now_utc();
    let mut beat = check("heartbeat", json!({}));
    assert!(
        probe().run(&beat, now).await.ok,
        "fresh: within its interval"
    );
    let late = now + time::Duration::seconds(120);
    assert_eq!(
        probe().run(&beat, late).await.error.as_deref(),
        Some("no heartbeat yet")
    );
    beat.last_beat_at = Some(late - time::Duration::seconds(10));
    assert!(probe().run(&beat, late).await.ok);
    beat.last_beat_at = Some(late - time::Duration::seconds(66));
    assert_eq!(
        probe().run(&beat, late).await.error.as_deref(),
        Some("no heartbeat for 66 s")
    );
    assert_eq!(
        probe().at(&beat, "tgt_node", late).await,
        Answer::Silent("a heartbeat runs at One only".into())
    );
}

#[tokio::test]
async fn a_node_does_not_vote_without_a_directory_or_with_headers() {
    let now = OffsetDateTime::now_utc();
    let mut c = check("tcp", json!({ "host": "127.0.0.1", "port": 9 }));
    assert_eq!(
        probe().at(&c, "tgt_node", now).await,
        Answer::Silent("no node is reachable from here".into())
    );
    c.sealed = Some("sealed".into());
    assert_eq!(
        probe().at(&c, "tgt_node", now).await,
        Answer::Silent("a check with headers runs at One only".into())
    );
}
