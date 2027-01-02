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

use super::{Boat, ORGS, SANDBOXES, enabled};

const ORG: &str = "team_11111111-2222-4333-8444-555555555555";
const OTHER: &str = "team_77777777-2222-4333-8444-555555555555";
const TOKEN: &str = "boat_fixture_only";
const ONE: &str = "bx_23456789";
const TWO: &str = "bx_3456789a";
const CURSOR: &str = "a+cursor&org=other";

fn credential(org: &str, key: &str) -> Credential {
    Credential::new()
        .with("organization_id", org)
        .with("token", key)
}

fn membership() -> Recording {
    Recording::get(
        ORGS,
        "",
        json!({
            "ok":true,"type":"org.list","orgs":[
                {"id":"personal","type":"personal"},
                {"id":OTHER,"type":"org","name":"Same name","active":true},
                {"id":ORG,"type":"org","name":"Same name","active":false}
            ]
        }),
    )
}

fn sandbox(id: &str) -> Value {
    json!({
        "id":id,"team":{"id":ORG,"name":"private"},"name":"private",
        "state":"idle","type":"default","access":"view","health":"ok","snapshotAvailable":true,
        "desktopUrl":"https://private.invalid/?key=private","createdBy":"private@example.invalid",
        "ip":"192.168.10.11","labels":{"apiKey":"private"},"variables":["private"],
        "url":"https://private.invalid/","ssh":"private","command":"private"
    })
}

fn page(extra: &str, sandboxes: Vec<Value>, more: bool) -> Recording {
    Recording::get(
        SANDBOXES,
        &format!("org={ORG}&orderBy=createdAt&sort=asc&limit=100{extra}"),
        json!({
            "ok":true,"type":"sandbox.list","sandboxes":Value::Array(sandboxes),
            "pageInfo":{"hasMore":more,"limit":100,"nextCursor":more.then_some(CURSOR)}
        }),
    )
}

fn detail(data: Vec<Value>) -> Recording {
    page(&format!("&q={ONE}"), data, false)
}

struct Fixture {
    server: RecordingStandIn,
    provider: Arc<Boat>,
    workspace: WorkspaceId,
}

impl Fixture {
    async fn new() -> Self {
        let server = RecordingStandIn::start(vec![
            membership(),
            page("", vec![sandbox(ONE)], true),
            page(
                "&cursor=a%2Bcursor%26org%3Dother",
                vec![sandbox(TWO)],
                false,
            ),
            detail(vec![sandbox(TWO), sandbox(ONE)]),
        ])
        .await
        .unwrap();
        server.require_bearer(TOKEN);
        Self {
            provider: Arc::new(Boat::new(server.url()).unwrap()),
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
        credential(ORG, TOKEN)
    }
    fn revoked(&self) -> Credential {
        credential(ORG, "boat_revoked")
    }
    fn expected(&self) -> BTreeMap<String, BTreeSet<String>> {
        BTreeMap::from([(
            kinds::SANDBOX.into(),
            BTreeSet::from([ONE.into(), TWO.into()]),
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
async fn read_only_conformance_scoped_paging_revocation_and_retry_after() {
    let f = Fixture::new().await;
    let report = run(&f).await.unwrap();
    assert_eq!((report.kinds, report.objects, report.pages), (1, 2, 2));
    assert!(f.requests().iter().all(|r| r.method == "GET"
        && r.body.is_empty()
        && !r.query.contains(TOKEN)
        && ((r.path == ORGS && r.query.is_empty())
            || (r.path == SANDBOXES && r.query.contains(ORG) && !r.query.contains("org=other")))));
}

#[tokio::test]
async fn changed_organization_is_refused_before_any_request() {
    let f = Fixture::new().await;
    let mut changed = credential(OTHER, TOKEN);
    changed.bind_external_id(ORG);
    let cx = f.cx(&changed);
    for error in [
        f.provider.verify(&cx).await.unwrap_err(),
        f.provider
            .list(&cx, kinds::SANDBOX, None)
            .await
            .unwrap_err(),
        f.provider
            .describe(&cx, kinds::SANDBOX, ONE, false)
            .await
            .unwrap_err(),
    ] {
        assert!(matches!(error, AccountError::Unauthorized(_)));
        let text = error.to_string();
        assert!(!text.contains(ORG) && !text.contains(OTHER) && !text.contains(TOKEN));
    }
    assert!(f.requests().is_empty());
}

#[tokio::test]
async fn empty_organization_keeps_identity_across_key_rotation_and_ignores_active_wallet() {
    let f = Fixture::new().await;
    let good = f.credential();
    let before = f.provider.verify(&f.cx(&good)).await.unwrap();
    assert_eq!(before.external_id, ORG);
    f.server.require_bearer("boat_replaced");
    let mut new = credential(ORG, "boat_replaced");
    new.bind_external_id(&before.external_id);
    f.server.answer(page("", vec![], false));
    assert_eq!(before, f.provider.verify(&f.cx(&new)).await.unwrap());
    let list = f
        .provider
        .list(&f.cx(&new), kinds::SANDBOX, None)
        .await
        .unwrap();
    assert!(list.objects.is_empty() && list.next.is_none());
}

#[tokio::test]
async fn membership_must_match_exactly_and_bound_key_must_authorize_this_wallet() {
    let f = Fixture::new().await;
    let good = f.credential();
    let cx = f.cx(&good);
    for orgs in [
        json!([{"id":ORG,"type":"personal"}]),
        json!([{"id":OTHER,"type":"org","name":ORG}]),
        json!([{"id":ORG,"type":"org"},{"id":ORG,"type":"org"}]),
    ] {
        let mut reply = membership();
        reply.body["orgs"] = orgs;
        f.server.answer(reply);
        assert!(f.provider.verify(&cx).await.is_err());
        assert!(f.provider.list(&cx, kinds::SANDBOX, None).await.is_err());
    }
    assert!(f.requests().iter().all(|r| r.path == ORGS));
    f.server.answer(membership());
    let mut denied = page("", vec![], false);
    denied.status = 403;
    denied.body = json!({"message":TOKEN});
    f.server.answer(denied);
    assert_eq!(
        f.provider.verify(&cx).await.unwrap_err(),
        AccountError::Forbidden {
            kind: kinds::SANDBOX.into()
        }
    );
}

#[tokio::test]
async fn verify_list_and_describe_fail_on_unscoped_or_mixed_sandboxes() {
    let f = Fixture::new().await;
    let good = f.credential();
    let cx = f.cx(&good);
    for team in [json!({"id":OTHER}), Value::Null, json!({})] {
        let mut other = sandbox(TWO);
        other["team"] = team;
        let mixed = vec![sandbox(ONE), other];
        f.server.answer(page("", mixed.clone(), false));
        f.server.answer(detail(mixed));
        assert!(matches!(
            f.provider.verify(&cx).await,
            Err(AccountError::Invalid(_))
        ));
        assert!(matches!(
            f.provider.list(&cx, kinds::SANDBOX, None).await,
            Err(AccountError::Invalid(_))
        ));
        assert!(matches!(
            f.provider.describe(&cx, kinds::SANDBOX, ONE, false).await,
            Err(AccountError::Invalid(_))
        ));
    }
}

#[tokio::test]
async fn only_known_metadata_is_exposed_and_an_exact_id_is_required() {
    let f = Fixture::new().await;
    let good = f.credential();
    let cx = f.cx(&good);
    let read = f
        .provider
        .describe(&cx, kinds::SANDBOX, ONE, false)
        .await
        .unwrap();
    assert_eq!(read.object.name, ONE);
    assert_eq!(read.object.kind, kinds::SANDBOX);
    assert_eq!(
        read.details,
        json!({"status":"idle","health":"ok","size":"default","access":"view","snapshot_available":true})
    );
    assert!(read.values.is_none() && read.object.tags.is_empty());
    assert!(
        !serde_json::to_string(&read.object)
            .unwrap()
            .contains("private")
    );
    f.server.answer(detail(vec![sandbox(TWO)]));
    assert!(matches!(
        f.provider.describe(&cx, kinds::SANDBOX, ONE, false).await,
        Err(AccountError::NotFound)
    ));
    let mut unknown = sandbox(ONE);
    for field in ["state", "access", "health", "type"] {
        unknown[field] = json!("private");
    }
    f.server.answer(detail(vec![unknown]));
    let read = f
        .provider
        .describe(&cx, kinds::SANDBOX, ONE, false)
        .await
        .unwrap();
    assert_eq!(
        read.details,
        json!({"status":"unknown","snapshot_available":true})
    );
}

#[tokio::test]
async fn preserves_lifecycle_and_does_not_advertise_or_describe_servers() {
    let f = Fixture::new().await;
    let good = f.credential();
    let cx = f.cx(&good);
    assert_eq!(f.provider.capabilities(), vec![kinds::SANDBOX]);
    assert_eq!(f.provider.read_cost(), 2);
    assert!(matches!(
        f.provider.describe(&cx, kinds::SERVER, ONE, false).await,
        Err(AccountError::Unsupported(_))
    ));
    assert!(matches!(
        f.provider.list(&cx, kinds::SERVER, None).await,
        Err(AccountError::Unsupported(_))
    ));
    assert!(matches!(
        f.provider.describe(&cx, kinds::SANDBOX, ONE, true).await,
        Err(AccountError::Unsupported(_))
    ));
    assert!(f.requests().is_empty());
    for (status, state) in [
        ("ready", "running"),
        ("idle", "running"),
        ("running", "running"),
        ("cloning", "unknown"),
        ("archiving", "unknown"),
        ("archived", "stopped"),
        ("error", "failed"),
        ("cancelled", "failed"),
    ] {
        let mut row = sandbox(ONE);
        row["state"] = json!(status);
        f.server.answer(detail(vec![row]));
        let read = f
            .provider
            .describe(&cx, kinds::SANDBOX, ONE, false)
            .await
            .unwrap();
        assert_eq!(read.object.state.as_str(), state);
        assert_eq!(read.details["status"], status);
    }
}

#[tokio::test]
async fn rejects_incomplete_paging_and_untrusted_inputs() {
    let f = Fixture::new().await;
    let good = f.credential();
    let cx = f.cx(&good);
    for org in ["personal", "acme", "team_123", "team_../../orgs"] {
        assert!(
            f.provider
                .verify(&f.cx(&credential(org, TOKEN)))
                .await
                .is_err()
        );
    }
    assert!(
        f.provider
            .verify(&f.cx(&credential(ORG, "box_legacy")))
            .await
            .is_err()
    );
    assert!(
        f.provider
            .describe(&cx, kinds::SANDBOX, "bx_123&org=other", false)
            .await
            .is_err()
    );
    assert!(
        f.provider
            .list(&cx, kinds::SANDBOX, Some(""))
            .await
            .is_err()
    );
    assert!(f.requests().is_empty());
    for info in [
        Value::Null,
        json!({"hasMore":true,"limit":100,"nextCursor":null}),
        json!({"hasMore":false,"limit":100}),
        json!({"hasMore":false,"limit":100,"nextCursor":"extra"}),
    ] {
        let mut bad = page("", vec![sandbox(ONE)], false);
        bad.body["pageInfo"] = info;
        f.server.answer(bad);
        assert!(matches!(
            f.provider.list(&cx, kinds::SANDBOX, None).await,
            Err(AccountError::Invalid(_))
        ));
    }
    f.server.answer(page(
        "&cursor=a%2Bcursor%26org%3Dother",
        vec![sandbox(TWO)],
        true,
    ));
    assert!(matches!(
        f.provider.list(&cx, kinds::SANDBOX, Some(CURSOR)).await,
        Err(AccountError::Invalid(_))
    ));
}

#[test]
fn enabled_only_by_explicit_configuration_and_never_an_endpoint_from_the_user() {
    assert!(!enabled(&Value::Null).unwrap());
    assert!(!enabled(&json!({})).unwrap());
    assert!(enabled(&json!({"enabled":true})).unwrap());
    assert!(enabled(&json!({"enabled":true,"api_base":"https://other.invalid"})).is_err());
}
