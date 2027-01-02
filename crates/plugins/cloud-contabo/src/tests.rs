#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "assertions on local fixtures"
)]

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use ever_one_account_api::testing::{Recorded, Recording, RecordingStandIn, Subject, run};
use ever_one_account_api::{AccountCx, AccountError, AccountProvider, Credential, kinds};
use ever_one_core::WorkspaceId;
use serde_json::{Value, json};

use super::{Contabo, INSTANCES, request_id, settings};

mod snapshots;

const FIRST: &str = "tenantId=DE&customerId=54321&page=1&size=100";
const TOKEN: &str = "stand-in-only";

fn credential(tenant: &str, customer: &str, token: &str) -> Credential {
    Credential::new()
        .with("tenant_id", tenant)
        .with("customer_id", customer)
        .with("token", token)
}

fn instance(id: u64) -> Value {
    json!({
        "tenantId":"DE","customerId":"54321","instanceId": id, "name":format!("vmd{id}"),
        "displayName": format!("guest-{id}"), "status": "running", "region": "EU",
        "dataCenter":"EU 1", "productId": "V5", "cpuCores": 2, "ramMb": "4096",
        "ipConfig": {"v4":{"ip":"45.33.1.1"},"v6":{"ip":"2600:3c03::1"}},
        "vHostName":"forbidden", "additionalIps":[{"v4":{"ip":"10.0.0.1"}}],
        "sshKeys": [123], "defaultUser":"root", "errorMessage": "forbidden"
    })
}

fn page(data: Vec<Value>, number: u32, results: u32) -> Recording {
    Recording::get(
        INSTANCES,
        &format!("tenantId=DE&customerId=54321&page={number}&size=100"),
        json!({
            "_pagination":{"page":number,"size":100,"totalPages":results.div_ceil(100),"totalElements":results},
            "data":Value::Array(data), "_links":{"next":"https://untrusted.invalid"}
        }),
    )
}

fn detail(data: Vec<Value>) -> Recording {
    Recording::get(
        &format!("{INSTANCES}/1"),
        "",
        json!({"data":Value::Array(data)}),
    )
}

struct Fixture {
    server: RecordingStandIn,
    provider: Arc<Contabo>,
    workspace: WorkspaceId,
}

impl Fixture {
    async fn new() -> Self {
        Self::inventory(false).await
    }

    async fn inventory(snapshot_inventory: bool) -> Self {
        let server = RecordingStandIn::start(vec![
            page((1..=100).map(instance).collect(), 1, 101),
            page(vec![instance(101)], 2, 101),
            detail(vec![instance(1)]),
        ])
        .await
        .unwrap();
        server.require_bearer(TOKEN);
        Self {
            provider: Arc::new(Contabo::new(server.url(), snapshot_inventory).unwrap()),
            workspace: WorkspaceId::new(),
            server,
        }
    }

    fn cx<'a>(&self, credential: &'a Credential) -> AccountCx<'a> {
        AccountCx {
            workspace: self.workspace,
            connection: "acc_local",
            credential,
            deadline: Instant::now() + Duration::from_secs(10),
        }
    }
}

#[async_trait]
impl Subject for Fixture {
    fn provider(&self) -> Arc<dyn AccountProvider> {
        self.provider.clone()
    }
    fn workspace(&self) -> WorkspaceId {
        self.workspace
    }
    fn credential(&self) -> Credential {
        credential("DE", "54321", TOKEN)
    }
    fn revoked(&self) -> Credential {
        credential("DE", "54321", "revoked-fixture")
    }
    fn expected(&self) -> BTreeMap<String, BTreeSet<String>> {
        BTreeMap::from([(
            kinds::SERVER.into(),
            (1..=101).map(|id| id.to_string()).collect(),
        )])
    }
    async fn rate_limit_next(&self, retry_after: Duration) {
        self.server.rate_limit_next(1, retry_after);
    }
    fn requests(&self) -> Vec<Recorded> {
        self.server.requests()
    }
}

#[tokio::test]
async fn read_only_conformance_paging_revocation_and_retry_after() {
    let f = Fixture::new().await;
    let report = run(&f).await.unwrap();
    assert_eq!((report.kinds, report.objects, report.pages), (1, 101, 2));
    assert!(f.requests().iter().all(|r| r.method == "GET"
        && r.path.starts_with(INSTANCES)
        && !r.query.contains(TOKEN)
        && r.body.is_empty()));
}

#[tokio::test]
async fn changed_tenant_or_customer_is_refused_before_any_request() {
    let f = Fixture::new().await;
    for mut changed in [
        credential("US", "54321", TOKEN),
        credential("DE", "12345", TOKEN),
    ] {
        changed.bind_external_id("DE:54321");
        let cx = f.cx(&changed);
        for error in [
            f.provider.verify(&cx).await.unwrap_err(),
            f.provider.list(&cx, kinds::SERVER, None).await.unwrap_err(),
            f.provider
                .list(&cx, kinds::SERVER, Some("2:101"))
                .await
                .unwrap_err(),
            f.provider
                .describe(&cx, kinds::SERVER, "1", false)
                .await
                .unwrap_err(),
        ] {
            assert!(matches!(error, AccountError::Unauthorized(_)));
            let text = error.to_string();
            assert!(!text.contains("54321") && !text.contains("12345") && !text.contains(TOKEN));
        }
    }
    assert!(f.requests().is_empty());
}

#[tokio::test]
async fn verifies_both_ids_across_token_rotation_and_refuses_an_unverifiable_empty_account() {
    let f = Fixture::new().await;
    let cred = f.credential();
    let before = f.provider.verify(&f.cx(&cred)).await.unwrap();
    assert_eq!(before.external_id, "DE:54321");
    f.server.require_bearer("replacement-fixture");
    let mut new = credential("DE", "54321", "replacement-fixture");
    new.bind_external_id(&before.external_id);
    let cx = f.cx(&new);
    let after = f.provider.verify(&cx).await.unwrap();
    assert_eq!(before, after);
    f.server.answer(page(Vec::new(), 1, 0));
    assert!(matches!(
        f.provider.verify(&cx).await,
        Err(AccountError::Invalid(_))
    ));
    assert!(matches!(
        f.provider.list(&cx, kinds::SERVER, None).await,
        Err(AccountError::Invalid(_))
    ));
}

#[tokio::test]
async fn rejects_unrelated_or_missing_identity_in_any_row_on_any_page_and_detail() {
    let f = Fixture::new().await;
    let cred = f.credential();
    let cx = f.cx(&cred);
    for field in ["customerId", "tenantId"] {
        for value in [json!("other"), Value::Null] {
            let mut other = instance(2);
            other[field] = value;
            f.server
                .answer(page(vec![instance(1), other.clone()], 1, 2));
            assert!(matches!(
                f.provider.verify(&cx).await,
                Err(AccountError::Invalid(_))
            ));
            f.server.answer(page(vec![other.clone()], 2, 101));
            assert!(matches!(
                f.provider.list(&cx, kinds::SERVER, Some("2:101")).await,
                Err(AccountError::Invalid(_))
            ));
            other["instanceId"] = json!(1);
            f.server.answer(detail(vec![other]));
            assert!(matches!(
                f.provider.describe(&cx, kinds::SERVER, "1", false).await,
                Err(AccountError::Invalid(_))
            ));
        }
    }
}

#[tokio::test]
async fn describe_matches_identity_and_only_returns_server_facts() {
    let f = Fixture::new().await;
    let cred = f.credential();
    let cx = f.cx(&cred);
    let read = f
        .provider
        .describe(&cx, kinds::SERVER, "1", false)
        .await
        .unwrap();
    assert_eq!(read.object.name, "guest-1");
    assert_eq!(read.object.state.as_str(), "running");
    assert_eq!(
        read.details,
        json!({
            "region":"EU", "zone":"EU 1","size":"V5", "status":"running", "memory_mib":4096,
            "vcpus":2, "ipv4":"45.33.1.1", "ipv6":"2600:3c03::1"
        })
    );
    assert!(read.object.tags.is_empty());
    assert!(read.values.is_none());
    let mut guest = instance(1);
    guest["ipConfig"] = json!({"v4":{"ip":"169.254.169.254"},"v6":{"ip":"::ffff:127.0.0.1"}});
    guest["status"] = json!("stopped");
    guest["displayName"] = json!("");
    guest["ramMb"] = json!(1024);
    f.server.answer(detail(vec![guest]));
    let stopped = f
        .provider
        .describe(&cx, kinds::SERVER, "1", false)
        .await
        .unwrap();
    assert_eq!(stopped.object.name, "vmd1");
    assert_eq!(stopped.details["memory_mib"], 1024);
    assert_eq!(stopped.object.state.as_str(), "stopped");
    assert!(stopped.details.get("ipv4").is_none() && stopped.details.get("ipv6").is_none());
    for bad in [vec![instance(2)], vec![instance(1), instance(2)], vec![]] {
        f.server.answer(detail(bad));
        assert!(matches!(
            f.provider.describe(&cx, kinds::SERVER, "1", false).await,
            Err(AccountError::Invalid(_))
        ));
    }
}

#[tokio::test]
async fn partial_or_changing_inventory_cannot_be_a_complete_listing() {
    let f = Fixture::new().await;
    let cred = f.credential();
    let cx = f.cx(&cred);
    for bad in [
        page(vec![instance(1)], 1, 101),
        page(vec![instance(1), instance(1)], 1, 2),
        page(vec![json!({"name":"no ID"})], 1, 1),
        Recording::get(INSTANCES, FIRST, json!({"data": [instance(1)]})),
    ] {
        f.server.answer(bad);
        assert!(matches!(
            f.provider.list(&cx, kinds::SERVER, None).await,
            Err(AccountError::Invalid(_))
        ));
    }
    assert!(matches!(
        f.provider.list(&cx, kinds::SERVER, Some("2:102")).await,
        Err(AccountError::Invalid(_))
    ));
}

#[test]
fn request_ids_are_unique_and_match_uuid_v4() {
    let id = request_id();
    assert_ne!(id, request_id());
    assert_eq!(
        id.split('-').map(str::len).collect::<Vec<_>>(),
        [8, 4, 4, 4, 12]
    );
    assert!(id.bytes().all(|b| b == b'-' || b.is_ascii_hexdigit()));
    assert_eq!(id.as_bytes()[14], b'4');
    assert!(matches!(id.as_bytes()[19], b'8' | b'9' | b'a' | b'b'));
}

#[tokio::test]
async fn refuses_invalid_ids_and_expired_contexts_locally_and_never_echoes_upstream_errors() {
    let f = Fixture::new().await;
    let cred = f.credential();
    let cx = f.cx(&cred);
    for bad in [
        credential("DE", "", TOKEN),
        credential("DE&tenantId=other", "54321", TOKEN),
        credential("DE", "1/2", TOKEN),
        credential("DE", "54321", "Bearer fake"),
    ] {
        assert!(matches!(
            f.provider.verify(&f.cx(&bad)).await,
            Err(AccountError::Invalid(_))
        ));
    }
    assert!(
        f.provider
            .describe(&cx, kinds::SERVER, "1", true)
            .await
            .is_err()
    );
    for id in ["0", "01", "+1", "1/../../account", "1?filter=2"] {
        assert!(
            f.provider
                .describe(&cx, kinds::SERVER, id, false)
                .await
                .is_err()
        );
    }
    let elapsed = AccountCx {
        deadline: Instant::now(),
        ..cx
    };
    assert!(f.provider.verify(&elapsed).await.is_err());
    assert!(
        f.provider
            .list(&cx, kinds::SERVER, Some("2:100"))
            .await
            .is_err()
    );
    assert!(f.requests().is_empty());
    let mut denied = Recording::get(INSTANCES, FIRST, json!({"message":TOKEN}));
    denied.status = 403;
    f.server.answer(denied);
    assert_eq!(
        f.provider.list(&cx, kinds::SERVER, None).await.unwrap_err(),
        AccountError::Forbidden {
            kind: kinds::SERVER.into()
        }
    );
}

#[test]
fn enabled_only_by_explicit_configuration_and_never_an_endpoint_from_the_user() {
    assert!(!settings(&Value::Null).unwrap().enabled);
    assert!(!settings(&json!({})).unwrap().enabled);
    assert!(settings(&json!({"enabled":true})).unwrap().enabled);
    assert!(settings(&json!({"enabled":true,"api_base":"https://other.invalid"})).is_err());
}
