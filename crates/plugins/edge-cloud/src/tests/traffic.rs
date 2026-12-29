use super::{
    Call, EdgeControl, EdgeSession, Error, Operation, Outcome, Phase, WRITE, World, setup,
};
use crate::{PrivateProbe, ProbeEvidence};
use async_trait::async_trait;
use ever_one_account_api::CredentialLender;
use ever_one_edge_cloud_api::{Deployment, PrivateRollout, UploadPlan};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Fault {
    Missing,
    WrongStage,
    Anonymous,
    LiveDrift,
    Public,
    Preview,
    LostFence,
    ChangedLedger,
}

pub(super) async fn switch(
    call: &Call<'_>,
    op: Operation,
    version: &str,
    id: &str,
) -> Result<Deployment, Error> {
    call.check(Phase::Before(op)).await?;
    call.check(Phase::After(op)).await?;
    Ok(Deployment {
        id: id.into(),
        version: version.into(),
    })
}

#[async_trait]
impl PrivateProbe for World {
    async fn observe(
        &self,
        p: &UploadPlan,
        op: Operation,
        expected: &Deployment,
    ) -> Result<ProbeEvidence, Error> {
        let fault = *self.failure.lock().unwrap();
        let mut serving = expected.clone();
        let mut settings = p.settings.clone();
        if op == Operation::Stage && fault == Some(Fault::WrongStage) {
            serving.version.clone_from(&p.version);
        }
        if op == Operation::Activate {
            match fault {
                Some(Fault::LiveDrift) => settings.clear(),
                Some(Fault::LostFence) => self.expire().await,
                Some(Fault::ChangedLedger) => {
                    sqlx::query("UPDATE records SET version=version+1 WHERE kind='script'")
                        .execute(&self.customer)
                        .await
                        .unwrap();
                }
                _ => (),
            }
        }
        Ok(ProbeEvidence {
            serving,
            gateway_version: p.gateway_version.clone(),
            route: p.rollout.as_ref().unwrap().route.clone(),
            settings,
            authenticated_status: 200,
            anonymous_denied: fault != Some(Fault::Anonymous),
            public_denied: op != Operation::Activate || fault != Some(Fault::Public),
            preview_denied: op != Operation::Activate || fault != Some(Fault::Preview),
        })
    }
}

fn intend(world: &World) {
    world.facts.lock().unwrap().plan.rollout = Some(PrivateRollout {
        route: "app_paper".into(),
        release_id: world.subject.release_id.clone(),
        previous_release: "old".into(),
    });
}

async fn customer(world: &World) -> (i64, String) {
    sqlx::query_as("SELECT version,release FROM records WHERE kind='script'")
        .fetch_one(&world.customer)
        .await
        .unwrap()
}

#[tokio::test]
#[ignore = "requires ONE_EDGE_TEST_SOCKET on an isolated PostgreSQL instance"]
async fn commit_under_the_same_fence_then_read_durable_active_receipt() {
    let (world, controller) = setup().await;
    intend(&world);
    let plan = world.approved(&controller).await;
    let hash = plan.hash().unwrap();
    let lender = CredentialLender::new();
    lender.install(world.clone()).unwrap();
    let edge = lender.bound_to("edge-cloud").unwrap();
    let session = EdgeSession::open(&*world, &edge, &world.person, &controller, &plan, WRITE)
        .await
        .unwrap();
    let result = session
        .deploy(world.artifact.edge_package(&plan).unwrap())
        .await
        .unwrap();
    assert_eq!(result.id, "live");
    assert_eq!(result.version, "new-version");
    assert_eq!(customer(&world).await, (2, "release-1".into()));
    let restart = world.controller().await;
    assert_eq!(
        restart.outcome(&world.person, &hash).await.unwrap(),
        Outcome::Active(result)
    );
    assert!(
        restart
            .check(&world.person, &plan, WRITE, Phase::Open)
            .await
            .is_err()
    );
    assert_eq!(customer(&world).await, (2, "release-1".into()));
}

#[tokio::test]
#[ignore = "requires ONE_EDGE_TEST_SOCKET on an isolated PostgreSQL instance"]
async fn cannot_inherit_upload_approval_or_skip_a_private_probe() {
    let (world, controller) = setup().await;
    let original = world.approved(&controller).await;
    intend(&world);
    *world.failure.lock().unwrap() = Some(Fault::Missing);
    assert!(controller.propose(&world.person).await.is_err());
    *world.failure.lock().unwrap() = None;
    assert!(
        controller
            .check(&world.person, &original, WRITE, Phase::Open)
            .await
            .is_err()
    );
    let plan = world.approved(&controller).await;
    controller
        .check(&world.person, &plan, WRITE, Phase::Open)
        .await
        .unwrap();
    for phase in [
        Phase::Before(Operation::Stage),
        Phase::Before(Operation::Activate),
        Phase::Commit(Deployment {
            id: "live".into(),
            version: "new-version".into(),
        }),
    ] {
        assert!(
            controller
                .check(&world.person, &plan, WRITE, phase)
                .await
                .is_err()
        );
    }
    assert_eq!(customer(&world).await, (1, "old".into()));
}

#[tokio::test]
#[ignore = "requires ONE_EDGE_TEST_SOCKET on an isolated PostgreSQL instance"]
async fn uncertainty_or_drift_at_either_probe_keeps_the_script_reserved() {
    for fault in [
        Fault::WrongStage,
        Fault::Anonymous,
        Fault::LiveDrift,
        Fault::Public,
        Fault::Preview,
        Fault::LostFence,
        Fault::ChangedLedger,
    ] {
        let (world, controller) = setup().await;
        intend(&world);
        *world.failure.lock().unwrap() = Some(fault);
        let plan = world.approved(&controller).await;
        let hash = plan.hash().unwrap();
        let lender = CredentialLender::new();
        lender.install(world.clone()).unwrap();
        let edge = lender.bound_to("edge-cloud").unwrap();
        let session = EdgeSession::open(&*world, &edge, &world.person, &controller, &plan, WRITE)
            .await
            .unwrap();
        assert!(
            session
                .deploy(world.artifact.edge_package(&plan).unwrap())
                .await
                .is_err(),
            "{fault:?}"
        );
        let restart = world.controller().await;
        assert_eq!(
            restart.outcome(&world.person, &hash).await.unwrap(),
            Outcome::Unknown
        );
        let step: String =
            sqlx::query_scalar("SELECT traffic FROM p_edge_cloud.uploads WHERE hash=$1")
                .bind(hash)
                .fetch_one(&restart.services.pool)
                .await
                .unwrap();
        assert_eq!(
            step,
            match fault {
                Fault::WrongStage | Fault::Anonymous => "stage_reply",
                Fault::LostFence | Fault::ChangedLedger => "healthy",
                _ => "live_reply",
            }
        );
        assert_eq!(customer(&world).await.1, "old");
        world.expire().await;
        assert!(
            restart
                .check(&world.person, &plan, WRITE, Phase::Open)
                .await
                .is_err()
        );
    }
}
