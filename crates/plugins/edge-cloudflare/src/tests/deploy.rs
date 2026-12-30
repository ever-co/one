use super::fixture::{Case, Fixture, VERSION, package, parts, plan};
use ever_one_edge_cloud_api::{EdgeUse, Operation, Phase, PrivateRollout, UploadPlan};
use serde_json::{Value, json};

fn approve(plan: &mut UploadPlan) {
    plan.rollout = Some(PrivateRollout {
        gateway_pin: format!("sha256:{}", "f".repeat(64)),
        release_id: "rel_2".into(),
        previous_release: "rel_1".into(),
        route: "app_paper".into(),
    });
}

#[tokio::test]
async fn an_existing_approval_cannot_be_extended_to_traffic() {
    let w = package(true, b"export default {}");
    let mut p = plan(&w);
    let fixture = Fixture::new(&p, Case::Ok).await;
    let original = p.hash().unwrap();
    let session = fixture.session(&p, EdgeUse::Write("run")).await.unwrap();
    assert!(session.deploy(parts(&w)).await.is_err());
    approve(&mut p);
    assert_ne!(original, p.hash().unwrap());
    assert!(fixture.session(&p, EdgeUse::Write("run")).await.is_err());
    assert!(fixture.world.log.lock().unwrap().posts.is_empty());
    let fixture = Fixture::new(&p, Case::Ok).await;
    assert!(fixture.upload(&p, &w).await.is_err());
    assert!(
        fixture
            .session(&p, EdgeUse::Read)
            .await
            .unwrap()
            .deploy(parts(&w))
            .await
            .is_err()
    );
    assert!(fixture.world.log.lock().unwrap().posts.is_empty());
}

#[tokio::test]
async fn zero_percent_then_full_traffic_for_only_the_probed_version() {
    for worker in [true, false] {
        let w = package(
            worker,
            if worker {
                b"export default {}"
            } else {
                b"static"
            },
        );
        let mut p = plan(&w);
        approve(&mut p);
        let fixture = Fixture::new(&p, Case::Ok).await;
        let live = fixture
            .session(&p, EdgeUse::Write("run"))
            .await
            .unwrap()
            .deploy(parts(&w))
            .await
            .unwrap();
        assert_eq!(live.version, VERSION);
        let log = fixture.world.log.lock().unwrap();
        let requests: Vec<Value> = log
            .posts
            .iter()
            .filter(|(path, _)| path.ends_with("/deployments"))
            .map(|(_, body)| serde_json::from_str(body).unwrap())
            .collect();
        assert_eq!(requests.len(), 2);
        assert_eq!(
            requests[0]["versions"],
            json!([{"version_id":p.version,"percentage":100},{"version_id":VERSION,"percentage":0}])
        );
        assert_eq!(
            requests[1]["versions"],
            json!([{"version_id":VERSION,"percentage":100}])
        );
        let writes: Vec<_> = log
            .phases
            .iter()
            .filter(|p| {
                matches!(
                    p,
                    Phase::Before(Operation::Stage | Operation::Activate)
                        | Phase::Probe(..)
                        | Phase::Commit(_)
                )
            })
            .collect();
        assert!(
            matches!(writes.as_slice(), [Phase::Before(Operation::Stage),Phase::Probe(Operation::Stage,_),Phase::Before(Operation::Activate),Phase::Probe(Operation::Activate,a),Phase::Commit(b)] if a==&live && b==&live)
        );
    }
}

#[tokio::test]
async fn no_repeat_on_lost_reply_and_no_progress_without_exact_readback_and_proofs() {
    let w = package(true, b"export default {}");
    let mut p = plan(&w);
    approve(&mut p);
    for (case, count) in [
        (Case::LostStage, 1),
        (Case::InexactStage, 1),
        (Case::ForeignDeployment, 1),
        (Case::StaleStage, 1),
        (Case::UnprovenStage, 1),
        (Case::LostActivation, 2),
        (Case::PreviewAfterSwitch, 2),
        (Case::UnprovenLive, 2),
    ] {
        let fixture = Fixture::new(&p, case).await;
        assert!(
            fixture
                .session(&p, EdgeUse::Write("run"))
                .await
                .unwrap()
                .deploy(parts(&w))
                .await
                .is_err()
        );
        if !matches!(case, Case::LostStage | Case::LostActivation) {
            assert!(fixture.recover(&p).await.is_err());
        }
        let log = fixture.world.log.lock().unwrap();
        assert_eq!(
            log.posts
                .iter()
                .filter(|(path, _)| path.ends_with("/deployments"))
                .count(),
            count
        );
        assert!(!log.phases.iter().any(|p| matches!(p, Phase::Commit(_))));
    }
}

#[tokio::test]
async fn read_back_the_approved_traffic_change_without_posting_it_again() {
    for case in [Case::LostStage, Case::LostActivation] {
        let w = package(true, b"export default {}");
        let mut p = plan(&w);
        approve(&mut p);
        let fixture = Fixture::new(&p, case).await;
        assert!(
            fixture
                .session(&p, EdgeUse::Write("run"))
                .await
                .unwrap()
                .deploy(parts(&w))
                .await
                .is_err()
        );
        assert_eq!(fixture.recover(&p).await.unwrap(), VERSION);
        let log = fixture.world.log.lock().unwrap();
        assert_eq!(log.borrowed, 2);
        let paths: Vec<_> = log.posts.iter().map(|(path, _)| path.as_str()).collect();
        assert_eq!(
            paths,
            [
                "scripts/paper/versions",
                "scripts/paper/deployments",
                "scripts/paper/deployments"
            ]
        );
        let op = if case == Case::LostStage {
            Operation::Stage
        } else {
            Operation::Activate
        };
        assert!(log.phases.iter().any(
            |p| matches!(p, Phase::Recheck(actual, d) if *actual == op && d.version == VERSION)
        ));
        assert!(matches!(log.phases.last(), Some(Phase::Commit(live)) if live.version == VERSION));
    }
}
