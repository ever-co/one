//! Spec 014 A5-3, A5-4, A5-8: the conformance suite against `platform-fake` — every case passes,
//! nothing is skipped.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::print_stderr,
    reason = "a test"
)]

use ever_one_platform_client::{ClientConfig, PlatformClient};
use ever_one_platform_conformance::{Subjects, fixture, run};

fn client(base: &str, caller: Option<&str>) -> PlatformClient {
    let config = ClientConfig::new(base);
    let config = match caller {
        Some(caller) => config.fake_caller(caller),
        None => config,
    };
    PlatformClient::new(config).expect("client")
}

#[tokio::test(flavor = "multi_thread")]
async fn the_fake_passes_every_case() {
    let config: ever_one_platform_fake::FakeConfig =
        serde_json::from_value(fixture::fake_config()).expect("the fixture configures the fake");
    let fake = ever_one_platform_fake::spawn(config).await.expect("spawn");
    let base = fake.base_url();
    let subjects = Subjects {
        a: client(&base, Some(fixture::CALLER_A)),
        b: client(&base, Some(fixture::CALLER_B)),
        stranger: client(&base, Some(fixture::STRANGER)),
        anonymous: client(&base, None),
    };
    let report = run(&subjects, &ulid::Ulid::new().to_string()[20..]).await;
    eprintln!("{}", report.summary());
    assert!(
        report.all_passed(),
        "platform-fake must pass every case:\n{}",
        report.summary()
    );
    assert!(
        report.cases.len() >= 30,
        "the suite ran: {}",
        report.cases.len()
    );
}

/// The fake's events are delivered at least once: with duplicates on, a consumer sees each id
/// twice and must dedupe.
#[tokio::test(flavor = "multi_thread")]
async fn duplicate_delivery_repeats_ids() {
    let mut config: ever_one_platform_fake::FakeConfig =
        serde_json::from_value(fixture::fake_config()).expect("config");
    config.duplicate_events = true;
    let fake = ever_one_platform_fake::spawn(config).await.expect("spawn");
    let a = client(&fake.base_url(), Some(fixture::CALLER_A));
    a.put_tenant_quota(
        "t",
        &ever_one_platform_api::provisioner::TenantQuota::default(),
        None,
    )
    .await
    .expect("tenant");
    let spec: ever_one_platform_api::provisioner::MachineSpec = serde_json::from_value(serde_json::json!({
        "instance_id": "i-1", "tenant_id": "t", "client_id": "c", "labels": { "engagement": "e" }, "mode": "production",
        "residency": "eu", "enrollment": { "token": "etie_x", "expires_at": "2030-01-01T00:00:00Z" }
    })).expect("spec");
    a.create_machine(&spec, None).await.expect("create");
    let page = a.events(None, 0).await.expect("events");
    let creating: Vec<_> = page
        .events
        .iter()
        .filter(|e| e.kind == "machine.creating")
        .collect();
    assert_eq!(creating.len(), 2, "delivered twice");
    assert_eq!(creating[0].id, creating[1].id, "with one id");
}
