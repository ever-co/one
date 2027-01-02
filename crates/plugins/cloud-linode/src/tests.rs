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

use super::{INSTANCES, Linode, account_id, enabled};

const FIRST: &str = "page=1&page_size=100";
const TOKEN: &str = "stand-in-only";
const ACCOUNT: &str = "ACE11111-2222-3333-BBBB444444444444";
const OTHER: &str = "ACE22222-2222-3333-BBBB444444444444";

fn instance(id: u64) -> Value {
    json!({
        "id": id, "label": format!("guest-{id}"), "status": "running", "region": "fr-par",
        "type": "g6-standard-2", "specs": { "vcpus": 2, "memory": 4096 },
        "ipv4": ["10.0.0.12", "169.254.169.254", "45.33.1.1"],
        "ipv6": "2600:3c03::1/128",
        "root_pass": "forbidden", "tags": ["forbidden"], "metadata": {"user_data": "forbidden"}
    })
}

fn page(data: &[Value], number: u32, results: u32) -> Recording {
    let body =
        json!({"page": number, "pages": results.div_ceil(100), "results": results, "data": data});
    let mut answer = Recording::get(INSTANCES, &format!("page={number}&page_size=100"), body);
    answer
        .headers
        .insert("X-Customer-UUID".into(), ACCOUNT.into());
    answer
}

fn detail(id: u64, guest: Value) -> Recording {
    let mut answer = Recording::get(&format!("{INSTANCES}/{id}"), "", guest);
    answer
        .headers
        .insert("X-Customer-UUID".into(), ACCOUNT.into());
    answer
}

struct Fixture {
    server: RecordingStandIn,
    provider: Arc<Linode>,
    workspace: WorkspaceId,
}

impl Fixture {
    async fn new() -> Self {
        let server = RecordingStandIn::start(vec![
            page(&(1..=100).map(instance).collect::<Vec<_>>(), 1, 101),
            page(&[instance(101)], 2, 101),
            detail(1, instance(1)),
        ])
        .await
        .unwrap();
        server.require_bearer(TOKEN);
        Self {
            provider: Arc::new(Linode::new(server.url()).unwrap()),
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
        Credential::new().with("token", TOKEN)
    }
    fn revoked(&self) -> Credential {
        Credential::new().with("token", "revoked-fixture")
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
async fn rotating_the_token_keeps_the_account_even_when_there_are_no_guests() {
    let f = Fixture::new().await;
    let cred = f.credential();
    let before = f.provider.verify(&f.cx(&cred)).await.unwrap();
    assert_eq!(before.external_id, "ace1111122223333bbbb444444444444");
    f.server.require_bearer("replacement-fixture");
    let mut new = Credential::new().with("token", "replacement-fixture");
    new.bind_external_id(&before.external_id);
    f.server.answer(page(&[], 1, 0));
    let after = f.provider.verify(&f.cx(&new)).await.unwrap();
    assert_eq!(before, after);
    assert!(
        f.provider
            .list(&f.cx(&new), kinds::SERVER, None)
            .await
            .unwrap()
            .objects
            .is_empty()
    );

    for id in ["", "invalid", "00000000-0000-0000-0000000000000000"] {
        let mut answer = Recording::get(INSTANCES, FIRST, json!({}));
        if !id.is_empty() {
            answer.headers.insert("X-Customer-UUID".into(), id.into());
        }
        f.server.answer(answer);
        assert!(matches!(
            f.provider.verify(&f.cx(&new)).await,
            Err(AccountError::Invalid(_))
        ));
    }
}

#[test]
fn multiple_customer_headers_cannot_prove_an_identity() {
    let mut headers = reqwest::header::HeaderMap::new();
    headers.append("x-customer-uuid", ACCOUNT.parse().unwrap());
    headers.append("x-customer-uuid", OTHER.parse().unwrap());
    assert!(matches!(
        account_id(&headers),
        Err(AccountError::Invalid(_))
    ));
}

#[tokio::test]
async fn every_successful_response_must_identify_the_saved_account() {
    let f = Fixture::new().await;
    let mut cred = f.credential();
    cred.bind_external_id(OTHER);
    let cx = f.cx(&cred);
    for error in [
        f.provider.verify(&cx).await.unwrap_err(),
        f.provider.list(&cx, kinds::SERVER, None).await.unwrap_err(),
        f.provider
            .describe(&cx, kinds::SERVER, "1", false)
            .await
            .unwrap_err(),
    ] {
        assert!(matches!(error, AccountError::Unauthorized(_)));
        let text = error.to_string();
        assert!(!text.contains(ACCOUNT) && !text.contains(OTHER) && !text.contains(TOKEN));
    }

    f.server
        .answer(Recording::get(&format!("{INSTANCES}/1"), "", instance(1)));
    assert!(matches!(
        f.provider.describe(&cx, kinds::SERVER, "1", false).await,
        Err(AccountError::Invalid(_))
    ));
}

#[tokio::test]
async fn a_later_page_requires_the_original_identity_even_without_a_stored_binding() {
    let f = Fixture::new().await;
    let mut cred = f.credential();
    let first = f
        .provider
        .list(&f.cx(&cred), kinds::SERVER, None)
        .await
        .unwrap();
    let next = first.next.as_deref().unwrap();
    let mut answer = page(&[instance(101)], 2, 101);
    answer.headers.clear();
    f.server.answer(answer);
    assert!(matches!(
        f.provider
            .list(&f.cx(&cred), kinds::SERVER, Some(next))
            .await,
        Err(AccountError::Invalid(_))
    ));
    let mut answer = page(&[instance(101)], 2, 101);
    answer
        .headers
        .insert("X-Customer-UUID".into(), OTHER.into());
    f.server.answer(answer);
    assert!(matches!(
        f.provider
            .list(&f.cx(&cred), kinds::SERVER, Some(next))
            .await,
        Err(AccountError::Invalid(_))
    ));
    cred.bind_external_id(ACCOUNT);
    assert!(matches!(
        f.provider
            .list(&f.cx(&cred), kinds::SERVER, Some(next))
            .await,
        Err(AccountError::Unauthorized(_))
    ));
    assert!(
        f.requests()
            .iter()
            .skip(1)
            .all(|r| r.query == "page=2&page_size=100")
    );
}

#[tokio::test]
async fn a_redirect_cannot_send_the_credential_to_a_second_endpoint() {
    let f = Fixture::new().await;
    let cred = f.credential();
    let mut redirect = Recording::get(INSTANCES, FIRST, json!({}));
    redirect.status = 307;
    redirect
        .headers
        .insert("Location".into(), "/v4/account".into());
    f.server.answer(redirect);
    assert!(matches!(
        f.provider.verify(&f.cx(&cred)).await,
        Err(AccountError::Invalid(_))
    ));
    assert_eq!(f.requests().len(), 1);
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
            "region":"fr-par", "size":"g6-standard-2", "status":"running", "memory_mib":4096,
            "vcpus":2, "ipv4":"45.33.1.1", "private_ipv4":"10.0.0.12", "ipv6":"2600:3c03::1"
        })
    );
    assert!(read.object.tags.is_empty());
    assert!(read.values.is_none());
    let mut guest = instance(2);
    guest["ipv4"] = json!(["127.0.0.1", "10.1.2.3"]);
    guest["ipv6"] = json!("2600:3c03::/64");
    guest["status"] = json!("offline");
    f.server.answer(detail(2, guest));
    let stopped = f
        .provider
        .describe(&cx, kinds::SERVER, "2", false)
        .await
        .unwrap();
    assert_eq!(stopped.object.state.as_str(), "stopped");
    assert!(stopped.details.get("ipv4").is_none() && stopped.details.get("ipv6").is_none());
    f.server.answer(detail(1, instance(2)));
    assert!(matches!(
        f.provider.describe(&cx, kinds::SERVER, "1", false).await,
        Err(AccountError::Invalid(_))
    ));
}

#[tokio::test]
async fn partial_or_changing_inventory_cannot_be_a_complete_listing() {
    let f = Fixture::new().await;
    let cred = f.credential();
    let cx = f.cx(&cred);
    for mut bad in [
        page(&[instance(1)], 1, 101),
        page(&[instance(1), instance(1)], 1, 2),
        page(&[json!({"label":"no ID"})], 1, 1),
        Recording::get(INSTANCES, FIRST, json!({"data": []})),
    ] {
        bad.headers.insert("X-Customer-UUID".into(), ACCOUNT.into());
        f.server.answer(bad);
        assert!(matches!(
            f.provider.list(&cx, kinds::SERVER, None).await,
            Err(AccountError::Invalid(_))
        ));
    }
    let drifted = "2:102:ace1111122223333bbbb444444444444";
    assert!(matches!(
        f.provider.list(&cx, kinds::SERVER, Some(drifted)).await,
        Err(AccountError::Invalid(_))
    ));
}

#[tokio::test]
async fn refuses_invalid_ids_and_expired_contexts_locally_and_never_echoes_upstream_errors() {
    let f = Fixture::new().await;
    let cred = f.credential();
    let cx = f.cx(&cred);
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
    assert!(!enabled(&Value::Null).unwrap());
    assert!(!enabled(&json!({})).unwrap());
    assert!(enabled(&json!({"enabled":true})).unwrap());
    assert!(enabled(&json!({"enabled":true,"api_base":"https://other.invalid"})).is_err());
}
