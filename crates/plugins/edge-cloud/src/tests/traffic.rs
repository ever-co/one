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
    IgnoredOverride,
    WrongRuntime,
    Delayed,
    LostSettlement,
    BeforeSettlement,
    Unreserved(Operation),
    NoWrite(Operation),
    During(Operation),
    LostReply(Operation),
}

pub(super) async fn switch(
    world: &World,
    call: &Call<'_>,
    op: Operation,
    version: &str,
    id: &str,
) -> Result<Deployment, Error> {
    let fault = *world.failure.lock().unwrap();
    if fault == Some(Fault::Unreserved(op)) {
        return Err(Error::Unavailable);
    }
    call.check(Phase::Before(op)).await?;
    if fault == Some(Fault::NoWrite(op)) {
        return Err(Error::Unavailable);
    }
    let deployed = Deployment {
        id: id.into(),
        version: version.into(),
    };
    world.changes.lock().unwrap().push((op, deployed.clone()));
    if fault == Some(Fault::During(op)) {
        return Err(Error::Unavailable);
    }
    call.check(Phase::After(op)).await?;
    if fault == Some(Fault::LostReply(op)) {
        return Err(Error::Unavailable);
    }
    Ok(deployed)
}

#[async_trait]
impl ever_one_edge_cloud_api::InvocationSource for World {
    async fn observed_version(
        &self,
        actor: &ever_one_core::Principal,
        plan: &UploadPlan,
        invocation: &ever_one_edge_cloud_api::Invocation,
    ) -> Result<Option<String>, Error> {
        assert_eq!(*actor, self.person);
        assert_eq!(invocation.status, 200);
        let fault = *self.failure.lock().unwrap();
        let mut reads = self.reads.lock().unwrap();
        reads.push(invocation.id.clone());
        if fault == Some(Fault::Delayed) && reads.len() == 1 {
            return Ok(None);
        }
        let changes = self.changes.lock().unwrap();
        let (op, deployment) = changes.last().unwrap();
        if *op == Operation::Activate && matches!(fault, Some(Fault::Public | Fault::Preview)) {
            return Err(Error::Conflict("public worker address"));
        }
        let ignored = matches!(
            (op, fault),
            (Operation::Stage, Some(Fault::IgnoredOverride))
                | (Operation::Activate, Some(Fault::WrongRuntime))
        );
        Ok(Some(if ignored {
            plan.version.clone()
        } else {
            deployment.version.clone()
        }))
    }
}

#[async_trait]
impl PrivateProbe for World {
    fn validate(&self, owner: &str, plan: &UploadPlan) -> Result<(), Error> {
        if owner == "one"
            && plan
                .rollout
                .as_ref()
                .is_some_and(|r| r.gateway_pin == super::digest('f'))
        {
            Ok(())
        } else {
            Err(Error::Unauthorized)
        }
    }

    async fn observe(
        &self,
        p: &UploadPlan,
        op: Operation,
        expected: &Deployment,
    ) -> Result<ProbeEvidence, Error> {
        let fault = *self.failure.lock().unwrap();
        self.checks.lock().unwrap().push(op);
        let mut serving = expected.clone();
        if op == Operation::Stage && fault == Some(Fault::WrongStage) {
            serving.id.clone_from(&p.deployment);
        }
        if op == Operation::Activate {
            match fault {
                Some(Fault::LiveDrift) => self.facts.lock().unwrap().plan.settings.clear(),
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
            route: p.rollout.as_ref().unwrap().route.clone(),
            invocation: ever_one_edge_cloud_api::Invocation {
                deployment: serving.id,
                staged: op == Operation::Stage,
                id: if op == Operation::Stage {
                    "AAAAAAAAAAAAAAAAAAAAAA"
                } else {
                    "BBBBBBBBBBBBBBBBBBBBBQ"
                }
                .into(),
                issued_at: p.created,
                host: "paper.example.com".into(),
                path: "/health".into(),
                status: 200,
            },
            anonymous_denied: fault != Some(Fault::Anonymous),
        })
    }
}

fn intend(world: &World) {
    world.facts.lock().unwrap().plan.rollout = Some(PrivateRollout {
        route: "app_paper".into(),
        gateway_pin: super::digest('f'),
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
        Fault::IgnoredOverride,
        Fault::WrongRuntime,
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
                Fault::WrongStage | Fault::Anonymous | Fault::IgnoredOverride => "stage_reply",
                Fault::LostFence | Fault::ChangedLedger => "healthy",
                _ => "live_reply",
            }
        );
        assert!(
            world
                .controller()
                .await
                .reconcile_settlement(&world.person, &plan, "deployment-1")
                .await
                .is_err()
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

mod recovery;

#[tokio::test]
#[ignore = "requires ONE_EDGE_TEST_SOCKET on an isolated PostgreSQL instance"]
async fn delayed_invocation_polls_the_same_order_without_a_second_probe_or_write() {
    let (world, controller) = setup().await;
    intend(&world);
    *world.failure.lock().unwrap() = Some(Fault::Delayed);
    let plan = world.approved(&controller).await;
    let lender = CredentialLender::new();
    lender.install(world.clone()).unwrap();
    let edge = lender.bound_to("edge-cloud").unwrap();
    EdgeSession::open(&*world, &edge, &world.person, &controller, &plan, WRITE)
        .await
        .unwrap()
        .deploy(world.artifact.edge_package(&plan).unwrap())
        .await
        .unwrap();
    assert_eq!(customer(&world).await, (2, "release-1".into()));
    assert_eq!(world.changes.lock().unwrap().len(), 2);
    assert_eq!(
        *world.checks.lock().unwrap(),
        [Operation::Stage, Operation::Activate]
    );
    let reads = world.reads.lock().unwrap();
    assert_eq!(reads.len(), 3);
    assert_eq!(reads[0], reads[1]);
    assert_ne!(reads[1], reads[2]);
}

async fn interrupted(fault: Fault) -> (std::sync::Arc<World>, UploadPlan) {
    let (world, controller) = setup().await;
    intend(&world);
    *world.failure.lock().unwrap() = Some(fault);
    let plan = world.approved(&controller).await;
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
            .is_err()
    );
    assert_eq!(
        customer(&world).await,
        if fault == Fault::LostSettlement {
            (2, "release-1".into())
        } else {
            (1, "old".into())
        }
    );
    assert_eq!(
        controller
            .outcome(&world.person, &plan.hash().unwrap())
            .await
            .unwrap(),
        Outcome::Unknown
    );
    *world.failure.lock().unwrap() = None;
    (world, plan)
}

#[tokio::test]
#[ignore = "requires ONE_EDGE_TEST_SOCKET on an isolated PostgreSQL instance"]
async fn recover_only_the_local_receipt_after_lost_customer_commit_reply() {
    let (world, plan) = interrupted(Fault::LostSettlement).await;
    let hash = plan.hash().unwrap();
    let before: (i64, i64) = sqlx::query_as("SELECT fence,until FROM leases")
        .fetch_one(&world.customer)
        .await
        .unwrap();
    world.expire().await;
    assert!(
        world
            .controller()
            .await
            .reconcile_settlement(&world.person, &plan, "other-program")
            .await
            .is_err()
    );
    *world.failure.lock().unwrap() = Some(Fault::Public);
    assert!(
        world
            .controller()
            .await
            .reconcile_settlement(&world.person, &plan, "deployment-1")
            .await
            .is_err()
    );
    assert_eq!(
        world
            .controller()
            .await
            .outcome(&world.person, &hash)
            .await
            .unwrap(),
        Outcome::Unknown
    );
    *world.failure.lock().unwrap() = None;
    let a = world.controller().await;
    let b = world.controller().await;
    let (a, b) = tokio::join!(
        a.reconcile_settlement(&world.person, &plan, "deployment-1"),
        b.reconcile_settlement(&world.person, &plan, "deployment-1")
    );
    assert_ne!(a.is_ok(), b.is_ok());
    let expected = Outcome::Active(Deployment {
        id: "live".into(),
        version: "new-version".into(),
    });
    assert_eq!(a.or(b).unwrap(), expected);
    assert_eq!(
        world
            .controller()
            .await
            .outcome(&world.person, &hash)
            .await
            .unwrap(),
        expected
    );
    let after: (i64, i64) = sqlx::query_as("SELECT fence,until FROM leases")
        .fetch_one(&world.customer)
        .await
        .unwrap();
    assert_eq!(after, before);
    assert_eq!(customer(&world).await, (2, "release-1".into()));
}

#[tokio::test]
#[ignore = "requires ONE_EDGE_TEST_SOCKET on an isolated PostgreSQL instance"]
async fn cannot_infer_a_settlement_from_a_successor_or_changed_generation() {
    for statement in [
        "UPDATE leases SET fence=fence+1",
        "UPDATE leases SET holder='another'",
        "UPDATE leases SET person='another'",
        "UPDATE records SET release='different' WHERE kind='script'",
        "UPDATE records SET version=version+1 WHERE kind='script'",
        "UPDATE records SET state='other' WHERE kind='gateway'",
    ] {
        let (world, plan) = interrupted(Fault::LostSettlement).await;
        sqlx::query(sqlx::AssertSqlSafe(statement))
            .execute(&world.customer)
            .await
            .unwrap();
        assert!(
            world
                .controller()
                .await
                .reconcile_settlement(&world.person, &plan, "deployment-1")
                .await
                .is_err()
        );
        assert_eq!(
            world
                .controller()
                .await
                .outcome(&world.person, &plan.hash().unwrap())
                .await
                .unwrap(),
            Outcome::Unknown
        );
    }
}
