use std::sync::Arc;

use super::{
    CredentialLender, Deployment, EdgeSession, Error, Fault, Operation, Outcome, UploadPlan, World,
    customer, interrupted,
};
use Operation::{Activate, Stage};

async fn recover(world: &Arc<World>, plan: &UploadPlan) -> Result<Deployment, Error> {
    let lender = CredentialLender::new();
    lender.install(world.clone()).unwrap();
    let edge = lender.bound_to("edge-cloud").unwrap();
    EdgeSession::recover_traffic(
        world.as_ref(),
        &edge,
        &world.person,
        &mut world.controller().await,
        plan,
        "deployment-1",
    )
    .await
}

fn writes(world: &World) -> Vec<Operation> {
    world
        .changes
        .lock()
        .unwrap()
        .iter()
        .map(|(op, _)| *op)
        .collect()
}

#[tokio::test]
#[ignore = "requires ONE_EDGE_TEST_SOCKET on an isolated PostgreSQL instance"]
async fn restart_at_each_traffic_boundary_preserves_fence_and_exactly_two_writes() {
    for fault in [
        Fault::Unreserved(Stage),
        Fault::During(Stage),
        Fault::LostReply(Stage),
        Fault::Unreserved(Activate),
        Fault::During(Activate),
        Fault::LostReply(Activate),
        Fault::BeforeSettlement,
    ] {
        let (world, plan) = interrupted(fault).await;
        let before: (String, i64) = sqlx::query_as("SELECT holder,fence FROM leases")
            .fetch_one(&world.customer)
            .await
            .unwrap();
        let (a, b) = tokio::join!(recover(&world, &plan), recover(&world, &plan));
        assert_ne!(a.is_ok(), b.is_ok(), "{fault:?}: {a:?}, {b:?}");
        let result = a.or(b).unwrap();
        assert_eq!(result.id, "live");
        let after: (String, i64) = sqlx::query_as("SELECT holder,fence FROM leases")
            .fetch_one(&world.customer)
            .await
            .unwrap();
        assert_eq!(before, after);
        assert!(recover(&world, &plan).await.is_err());
        assert_eq!(writes(&world), [Stage, Activate]);
        assert_eq!(customer(&world).await, (2, "release-1".into()));
        assert_eq!(
            world
                .controller()
                .await
                .outcome(&world.person, &plan.hash().unwrap())
                .await
                .unwrap(),
            Outcome::Active(result)
        );
    }
}

#[tokio::test]
#[ignore = "requires ONE_EDGE_TEST_SOCKET on an isolated PostgreSQL instance"]
async fn never_resend_an_ambiguous_request_or_bypass_a_probe() {
    for fault in [
        Fault::NoWrite(Stage),
        Fault::NoWrite(Activate),
        Fault::Unreserved(Activate),
        Fault::BeforeSettlement,
        Fault::WrongStage,
        Fault::LiveDrift,
        Fault::LostSettlement,
    ] {
        let (world, plan) = interrupted(fault).await;
        let before = writes(&world);
        let ledger = customer(&world).await;
        if matches!(fault, Fault::Unreserved(Activate) | Fault::BeforeSettlement) {
            world.changes.lock().unwrap().last_mut().unwrap().1.id = "different".into();
        }
        if matches!(fault, Fault::WrongStage | Fault::LiveDrift) {
            *world.failure.lock().unwrap() = Some(fault);
        }
        for _ in 0..2 {
            assert!(recover(&world, &plan).await.is_err(), "{fault:?}");
        }
        assert_eq!(writes(&world), before);
        assert_eq!(customer(&world).await, ledger);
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

#[tokio::test]
#[ignore = "requires ONE_EDGE_TEST_SOCKET on an isolated PostgreSQL instance"]
async fn expiry_or_supersession_never_claims_another_lease() {
    for sql in [
        "UPDATE test_clock SET stamp=stamp+121",
        "UPDATE leases SET fence=fence+1",
        "UPDATE leases SET holder='another'",
        "UPDATE leases SET person='another'",
        "UPDATE records SET version=version+1 WHERE kind='script'",
    ] {
        let (world, plan) = interrupted(Fault::LostReply(Stage)).await;
        sqlx::query(sqlx::AssertSqlSafe(sql))
            .execute(&world.customer)
            .await
            .unwrap();
        let before: (String, i64, i64) = sqlx::query_as("SELECT holder,fence,until FROM leases")
            .fetch_one(&world.customer)
            .await
            .unwrap();
        assert!(recover(&world, &plan).await.is_err(), "{sql}");
        let after: (String, i64, i64) = sqlx::query_as("SELECT holder,fence,until FROM leases")
            .fetch_one(&world.customer)
            .await
            .unwrap();
        assert_eq!(before, after);
        assert_eq!(writes(&world), [Stage]);
        assert_eq!(customer(&world).await.1, "old");
    }
}
