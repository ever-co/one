use super::fixture::{Case, Fixture, VERSION, package, plan};
use ever_one_core::Principal;
use ever_one_edge_cloud_api::{
    Invocation, InvocationSource, PrivateRollout, ProviderError as Error, UploadPlan,
};
use serde_json::{Value, json};
use time::OffsetDateTime;

const MARKER: &str = "AAAAAAAAAAAAAAAAAAAAAA";

pub(super) fn reply(case: Case, body: &[u8], account: &str, old: &str) -> Value {
    let query: Value = serde_json::from_slice(body).unwrap();
    let from = query["timeframe"]["from"].as_i64().unwrap();
    let end = query["timeframe"]["to"].as_i64().unwrap();
    assert!((1..=60000).contains(&(end - from)));
    assert_eq!(query["dry"], true);
    assert_eq!(query["view"], "events");
    assert_eq!(query["limit"], 2);
    let params = &query["parameters"];
    assert_eq!(params["filterCombination"], "and");
    assert_eq!(
        params["filters"],
        json!([
            {"key":"$metadata.type","type":"string","operation":"=","value":"cf-worker-event"},
            {"key":"$workers.scriptName","type":"string","operation":"=","value":"paper"},
            {"key":"$workers.event.request.headers.x-ever-probe-id","type":"string","operation":"=","value":MARKER}
        ])
    );
    assert!(!query.to_string().contains(VERSION));
    let mut row = json!({
        "timestamp":from+10,
        "$metadata":{"account":account,"type":"cf-worker-event","requestId":"provider-id"},
        "$workers":{
            "scriptName":"paper","eventType":"fetch","outcome":"ok","truncated":false,
            "scriptVersion":{"id":VERSION},
            "event":{"request":{
                "method":"GET","url":"https://paper.example.com/health",
                "headers":{"x-ever-probe-id":MARKER,"x-ever-identity":"fixture-private"}
            },"response":{"status":200}}
        }
    });
    let worker = &mut row["$workers"];
    match case {
        Case::DelayedLog => return json!({"events":{"count":0,"events":[]}}),
        Case::AmbiguousLog => return json!({"events":{"count":2,"events":[row,row]}}),
        Case::Stale => worker["scriptVersion"]["id"] = json!(old),
        Case::MissingVersionLog => worker["scriptVersion"] = Value::Null,
        Case::PreviewLog => worker["preview"] = json!({"id":"preview"}),
        Case::TruncatedLog => worker["truncated"] = json!(true),
        Case::WrongScriptLog => worker["scriptName"] = json!("another"),
        Case::WrongStatusLog => worker["event"]["response"]["status"] = json!(500),
        Case::WrongPathLog => {
            worker["event"]["request"]["url"] = json!("https://paper.example.com/other");
        }
        Case::ReplayLog => {
            worker["event"]["request"]["headers"]["x-ever-probe-id"] = json!("other");
        }
        Case::DuplicateMarker => {
            worker["event"]["request"]["headers"]["X-Ever-Probe-Id"] = json!(MARKER);
        }
        Case::CustomLog => row["$metadata"]["type"] = json!("cf-worker-log"),
        Case::WrongAccountLog => row["$metadata"]["account"] = json!("other"),
        Case::StaleLog => row["timestamp"] = json!(from - 1),
        _ => (),
    }
    json!({"events":{"count":1,"events":[row]}})
}

pub(super) fn current(case: Case, hash: &str, old: &str) -> Value {
    if case == Case::FullTraffic {
        return json!({"deployments":[{"id":"66666666-aaaa-bbbb-cccc-abcdef012345","strategy":"percentage",
            "annotations":{"workers/message":hash},"versions":[{"version_id":VERSION,"percentage":100}]}]});
    }
    json!({"deployments":[{
        "id":"55555555-aaaa-bbbb-cccc-abcdef012345","strategy":"percentage",
        "annotations":{"workers/message":if case==Case::ForeignDeployment {"other"} else {hash}},
        "versions":[{"version_id":old,"percentage":100},
            {"version_id":VERSION,"percentage":i32::from(case==Case::InexactStage)}]
    }]})
}

fn order() -> (UploadPlan, Invocation) {
    let mut p = plan(&package(true, b"export default {}"));
    p.rollout = Some(PrivateRollout {
        gateway_pin: format!("sha256:{}", "f".repeat(64)),
        release_id: "new".into(),
        previous_release: "old".into(),
        route: "app_paper".into(),
    });
    let now = OffsetDateTime::now_utc().unix_timestamp();
    p.created = now - 300;
    (
        p,
        Invocation {
            id: MARKER.into(),
            staged: true,
            deployment: "55555555-aaaa-bbbb-cccc-abcdef012345".into(),
            issued_at: now - 2,
            host: "paper.example.com".into(),
            path: "/health".into(),
            status: 200,
        },
    )
}

#[tokio::test]
async fn late_record_cannot_prove_a_previous_deployment() {
    let (p, mut check) = order();
    let f = Fixture::new(&p, Case::FullTraffic).await;
    let source = f.ledger(&p, VERSION);
    assert!(
        source
            .observed_version(&Principal::System, &p, &check)
            .await
            .is_err()
    );
    check.staged = false;
    assert!(
        source
            .observed_version(&Principal::System, &p, &check)
            .await
            .is_err()
    );
    check.deployment = "66666666-aaaa-bbbb-cccc-abcdef012345".into();
    assert_eq!(
        source
            .observed_version(&Principal::System, &p, &check)
            .await
            .unwrap()
            .as_deref(),
        Some(VERSION)
    );
}

#[tokio::test]
async fn observe_only_the_active_and_private_worker() {
    let (p, check) = order();
    for (case, expected) in [(Case::Ok, Some(VERSION)), (Case::DelayedLog, None)] {
        let f = Fixture::new(&p, case).await;
        let found = f
            .ledger(&p, VERSION)
            .observed_version(&Principal::System, &p, &check)
            .await
            .unwrap();
        assert_eq!(found.as_deref(), expected);
        let log = f.world.log.lock().unwrap();
        assert_eq!(log.posts.len(), 1);
        assert_eq!(log.borrowed, 1);
        if let Some(id) = expected {
            assert_eq!(log.reads, 4);
            let short = id.split('-').next().unwrap();
            assert_eq!(
                log.outside,
                [
                    "paper.sandbox.workers.dev/".to_owned(),
                    "paper.sandbox.workers.dev/health".to_owned(),
                    format!("{short}-paper.sandbox.workers.dev/"),
                    format!("{short}-paper.sandbox.workers.dev/health"),
                ]
            );
        } else {
            assert_eq!(log.reads, 0);
            assert!(log.outside.is_empty());
        }
    }
}

#[tokio::test]
async fn ambiguous_or_contradictory_evidence_fails_without_exposing_raw_events() {
    let (p, check) = order();
    for case in [
        Case::Stale,
        Case::ForeignDeployment,
        Case::InexactStage,
        Case::StaleGateway,
        Case::DirectResponse,
        Case::VersionResponse,
        Case::VersionRedirect,
        Case::ForeignSubdomain,
        Case::AliasConflict,
        Case::Public,
        Case::Preview,
        Case::UnknownVisibility,
        Case::WrongAccountLog,
        Case::ReplayLog,
        Case::AmbiguousLog,
        Case::StaleLog,
        Case::CustomLog,
        Case::PreviewLog,
        Case::TruncatedLog,
        Case::WrongStatusLog,
        Case::WrongPathLog,
        Case::WrongScriptLog,
        Case::MissingVersionLog,
        Case::DuplicateMarker,
        Case::Denied,
        Case::Redirect,
        Case::Unavailable,
        Case::RateLimit,
    ] {
        let f = Fixture::new(&p, case).await;
        let err = f
            .ledger(&p, VERSION)
            .observed_version(&Principal::System, &p, &check)
            .await
            .unwrap_err();
        assert!(!format!("{err:?}").contains("fixture-"));
        assert_eq!(f.world.log.lock().unwrap().posts.len(), 1);
        assert!(
            !f.world
                .log
                .lock()
                .unwrap()
                .outside
                .iter()
                .any(|url| url == "followed")
        );
        if case == Case::RateLimit {
            assert!(matches!(err, Error::RateLimited(_)));
        }
    }
}

#[tokio::test]
async fn do_not_look_up_unapproved_foreign_or_unbounded_requests() {
    let (p, mut check) = order();
    let f = Fixture::new(&p, Case::Ok).await;
    let source = f.ledger(&p, VERSION);
    let mut other = p.clone();
    other.target = "foreign".into();
    assert!(
        source
            .observed_version(&Principal::System, &other, &check)
            .await
            .is_err()
    );
    other = p.clone();
    other.rollout = None;
    assert!(
        source
            .observed_version(&Principal::System, &other, &check)
            .await
            .is_err()
    );
    assert_eq!(f.world.log.lock().unwrap().borrowed, 0);
    check.issued_at -= 200;
    assert!(
        source
            .observed_version(&Principal::System, &p, &check)
            .await
            .is_err()
    );
    check.issued_at += 200;
    check.id = "*".into();
    assert!(
        source
            .observed_version(&Principal::System, &p, &check)
            .await
            .is_err()
    );
    assert!(f.world.log.lock().unwrap().posts.is_empty());
}
