//! SQLite faults are real failed writes. No response or recovery secret
//! can escape from a half-written first administration record.
use super::{Admission, Backend, Store};
use ever_one_app_gateway_core::{
    Answered, Entry, FirstClaim, Hash, Person, Pin, Profile, Reach, Session, SessionKind, Settings,
    StoreOp,
};
use ever_one_crypto::es256::Es256Signer;
use serde_json::Value;

async fn installed() -> (Store, super::Enrollment) {
    let store = Store::ephemeral().await.unwrap();
    let node = store.enroll(&settings(), &public()).await.unwrap();
    let Backend::Sqlite(pool) = &store.0 else {
        panic!("SQLite")
    };
    sqlx::query("INSERT INTO gtw_policy (one,revision,version,kept,parts) VALUES(1,2,1,'{}','[]')")
        .execute(pool)
        .await
        .unwrap();
    node.arm([1; 32], 1050, 1020).await.unwrap();
    let distinct = std::array::from_fn(|i| Hash([u8::try_from(i).unwrap(); 32]));
    assert!(matches!(
        store.step(&first(1023, 2, &distinct), &[]).await,
        Answered::Done
    ));
    assert!(matches!(
        node.observe(1023).await.unwrap(),
        Admission::Claimed
    ));
    (store, node)
}

#[tokio::test]
async fn recovery_budget_persists_and_resets_after_fifteen_minutes() {
    let (store, _node) = installed().await;
    let check = |at| StoreOp::RecoveryLookup {
        hash: Hash([17; 32]),
        at,
    };
    for _ in 0..5 {
        assert!(matches!(
            store.step(&check(2_000_000), &[]).await,
            Answered::Recovery(None)
        ));
    }
    let valid = |at| StoreOp::RecoveryLookup {
        hash: Hash([2; 32]),
        at,
    };
    assert!(matches!(
        store.step(&valid(2_899_999), &[]).await,
        Answered::RecoveryLimited
    ));
    assert!(matches!(
        store.step(&valid(2_900_000), &[]).await,
        Answered::Recovery(Some(_))
    ));
}

#[tokio::test]
async fn failed_code_redemption_keeps_the_code_and_previous_session() {
    let (store, _node) = installed().await;
    let Backend::Sqlite(pool) = &store.0 else {
        panic!("SQLite")
    };
    sqlx::query("CREATE TRIGGER break_insert BEFORE INSERT ON gtw_sessions BEGIN SELECT RAISE(FAIL,'fixture'); END")
        .execute(pool).await.unwrap();
    let StoreOp::FirstClaim { mut session, .. } = first(1024, 2, &[Hash([5; 32]); 10]) else {
        panic!("fixture")
    };
    let previous = StoreOp::LocalAdmin { hash: session.hash };
    session.hash = Hash([20; 32]);
    let hash = Hash([3; 32]);
    let redeem = |revision| StoreOp::RecoveryUse {
        hash,
        session: session.clone(),
        revision,
    };
    assert!(matches!(store.step(&redeem(1), &[]).await, Answered::Stale));
    assert!(matches!(store.step(&redeem(2), &[]).await, Answered::Away));
    assert!(matches!(store.step(&previous, &[]).await, Answered::Done));
    let check = StoreOp::RecoveryLookup {
        hash,
        at: 1_025_000,
    };
    assert!(matches!(
        store.step(&check, &[]).await,
        Answered::Recovery(Some(_))
    ));
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn failed_owner_audit_keeps_all_codes_and_sessions() {
    let (store, node) = installed().await;
    let Backend::Sqlite(pool) = &store.0 else {
        panic!("SQLite")
    };
    sqlx::query("CREATE TRIGGER break_reset BEFORE INSERT ON gtw_audit BEGIN SELECT RAISE(FAIL,'fixture'); END")
        .execute(pool).await.unwrap();
    assert!(node.reset([8; 32], 1_025_000, "req_fixture").await.is_err());
    assert!(matches!(
        node.observe(1026).await.unwrap(),
        Admission::Claimed
    ));
    let previous = StoreOp::LocalAdmin {
        hash: Hash([5; 32]),
    };
    assert!(matches!(store.step(&previous, &[]).await, Answered::Done));
    let counted: i64 =
        sqlx::query_scalar("SELECT count(*) FROM gtw_recovery WHERE used_at IS NULL")
            .fetch_one(pool)
            .await
            .unwrap();
    assert_eq!(counted, 10);
}

fn public() -> Value {
    let (_, signer) = Es256Signer::generate().unwrap();
    signer.public().jwk(&signer.public().thumbprint())
}

fn settings() -> Settings {
    Settings {
        gateway: "gtw_setup".into(),
        workspace: "wks_setup".into(),
        home: "apps.example.org".into(),
        profile: Profile::Web,
        entry: Entry {
            local_socket: true,
            ranges: Vec::new(),
        },
        reach: Reach::Node,
        pin: Pin {
            key: public().as_object().unwrap().clone(),
            owner: "cp_fixture".into(),
        },
    }
}

fn first(at: u64, revision: u64, recovery: &[Hash; 10]) -> StoreOp {
    StoreOp::FirstClaim {
        claim: Box::new(FirstClaim {
            offer: Hash([1; 32]),
            recovery: *recovery,
        }),
        session: Box::new(Session {
            hash: Hash([5; 32]),
            kind: SessionKind::Home,
            sid: "ses_first".into(),
            host: "apps.example.org".into(),
            person: Person {
                id: "per_first".into(),
                source: "local-admin".into(),
                ..Person::default()
            },
            signed_in_at: at * 1000,
            seen_at: at * 1000,
            ends_at: (at + 600) * 1000,
        }),
        revision,
    }
}

#[tokio::test]
async fn enrollment_is_bound_to_the_actual_control_and_policy_pins() {
    let store = Store::ephemeral().await.unwrap();
    let mut trusted = settings();
    let control = public();
    assert!(!store.enrolled().await.unwrap());
    let mut unexpected = control.clone();
    unexpected["d"] = "unexpected".into();
    assert!(store.enroll(&trusted, &unexpected).await.is_err());
    assert!(
        store
            .enroll(&trusted, &Value::Object(trusted.pin.key.clone()))
            .await
            .is_err()
    );
    trusted.reach = Reach::Machine;
    assert!(store.enroll(&trusted, &control).await.is_err());
    trusted.reach = Reach::Node;
    assert!(!store.enrolled().await.unwrap());
    let enrollment = store.enroll(&trusted, &control).await.unwrap();
    assert!(store.enrolled().await.unwrap());
    assert!(enrollment.arm([1; 32], 2020, 2000).await.is_err());
    assert!(store.enroll(&trusted, &public()).await.is_err());
    trusted.pin.owner = "cp_changed".into();
    assert!(store.enroll(&trusted, &control).await.is_err());
    trusted.pin.owner = "cp_fixture".into();
    assert!(store.enroll(&trusted, &control).await.is_ok());
    trusted.pin.key = public().as_object().unwrap().clone();
    assert!(store.enroll(&trusted, &control).await.is_err());
}

#[tokio::test]
async fn failed_and_stale_claims_never_consume_the_live_invitation() {
    let store = Store::ephemeral().await.unwrap();
    let settings = settings();
    let control = public();
    let node = store.enroll(&settings, &control).await.unwrap();
    let Backend::Sqlite(pool) = &store.0 else {
        panic!("expected SQLite")
    };
    // Only the revision matters to the atomic write. The process fixture
    // starts from an actual signed policy via the normal authenticated link.
    sqlx::query("INSERT INTO gtw_policy (one,revision,version,kept,parts) VALUES(1,2,1,'{}','[]')")
        .execute(pool)
        .await
        .unwrap();
    node.arm([2; 32], 1020, 1000).await.unwrap();
    assert!(node.arm([1; 32], 1050, 1001).await.is_err());
    assert!(matches!(
        node.observe(1020).await.unwrap(),
        Admission::Unclaimed
    ));
    node.arm([1; 32], 1050, 1020).await.unwrap();
    let distinct = std::array::from_fn(|i| Hash([u8::try_from(i).unwrap(); 32]));
    let admin = StoreOp::LocalAdmin {
        hash: Hash([5; 32]),
    };
    for op in [
        first(1021, 1, &distinct),
        first(1050, 2, &distinct),
        admin.clone(),
    ] {
        assert!(matches!(store.step(&op, &[]).await, Answered::Stale));
    }
    // Duplicate the second recovery hash to fail after the offer was
    // conditionally consumed and the first recovery row was inserted.
    let duplicate = first(1021, 2, &[Hash([8; 32]); 10]);
    assert!(matches!(store.step(&duplicate, &[]).await, Answered::Away));
    assert!(matches!(
        node.observe(1022).await.unwrap(),
        Admission::Offered { .. }
    ));
    let count =
        || sqlx::query_scalar::<_, i64>("SELECT count(*) FROM gtw_recovery").fetch_one(pool);
    assert_eq!(count().await.unwrap(), 0);
    let valid = first(1023, 2, &distinct);
    assert!(matches!(store.step(&valid, &[]).await, Answered::Done));
    assert!(matches!(store.step(&valid, &[]).await, Answered::Stale));
    assert!(matches!(store.step(&admin, &[]).await, Answered::Done));
    assert_eq!(count().await.unwrap(), 10);
    let resumed = store.enroll(&settings, &control).await.unwrap();
    assert!(resumed.claimed());
    assert!(resumed.arm([3; 32], 2050, 2000).await.is_err());
}
