#![allow(clippy::unwrap_used, reason = "assertions on local fixtures")]

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use ever_one_account_api::testing::{Recorded, Recording, RecordingStandIn, Subject, run};
use ever_one_account_api::{AccountCx, AccountError, AccountProvider, Credential, kinds};
use ever_one_core::WorkspaceId;
use serde_json::{Value, json};

use super::{Ovhcloud, scope, settings};

const PROJECT: &str = "11111111222233334444555555555555";
const ROOT: &str = "/1.0/cloud/project/11111111222233334444555555555555";
const ID: &str = "11111111-2222-3333-4444-555555555555";
const SECOND: &str = "22222222-3333-4444-5555-666666666666";
const TOKEN: &str = "stand-in-only";

fn credential(region: &str, project: &str, token: &str) -> Credential {
    Credential::new()
        .with("region", region)
        .with("project", project)
        .with("token", token)
}

fn instance(id: &str, status: &str) -> Value {
    json!({
        "id":id, "name":"api", "status":status, "region":"GRA11", "availabilityZone":"zone1",
        "flavor":{"name":"b3-8","vcpus":2}, "imageId":"image1",
        "sshKey":{"publicKey":"forbidden"}, "rescuePassword":"forbidden",
        "ipAddresses":[
            {"type":"private","ip":"10.12.0.4"},
            {"type":"public","ip":"169.254.169.254"},
            {"type":"public","ip":"10.1.1.1"},
            {"type":"floating","ip":"51.38.1.2"},
            {"type":"public","ip":"51.38.1.3"},
            {"type":"public","ip":"2001:41d0::1"},
        ]
    })
}

fn listing(body: Value) -> Recording {
    Recording::get(&format!("{ROOT}/instance"), "", body)
}

fn snapshot(id: &str) -> Value {
    json!({
        "id":id, "region":"GRA11", "status":"active", "type":"linux",
        "creationDate":"2026-12-29T01:02:03Z", "size":1.5, "minDisk":20,
        "name":TOKEN, "user":"forbidden", "tags":["forbidden"],
        "url":"https://forbidden.invalid/", "metadata":{"password":TOKEN}
    })
}

fn snapshots(body: Value) -> Recording {
    Recording::get(&format!("{ROOT}/snapshot"), "", body)
}

struct Fixture {
    server: RecordingStandIn,
    provider: Arc<Ovhcloud>,
    workspace: WorkspaceId,
}

impl Fixture {
    async fn new() -> Self {
        Self::configured(false).await
    }

    async fn configured(snapshot_inventory: bool) -> Self {
        let mut row = snapshot(ID);
        row["canBeDeleted"] = json!(false);
        let server = RecordingStandIn::start(vec![
            Recording::get(
                ROOT,
                "",
                json!({"project_id":PROJECT,"status":"ok","iam":{"id":"forbidden"}}),
            ),
            listing(json!([instance(ID, "ACTIVE"), instance(SECOND, "SHUTOFF")])),
            Recording::get(&format!("{ROOT}/instance/{ID}"), "", instance(ID, "ACTIVE")),
            snapshots(json!([row])),
            Recording::get(&format!("{ROOT}/snapshot/{ID}"), "", snapshot(ID)),
        ])
        .await
        .unwrap();
        server.require_bearer(TOKEN);
        let mut provider = Ovhcloud::new(snapshot_inventory).unwrap();
        provider.stand_in = Some(server.url().into());
        Self {
            server,
            provider: Arc::new(provider),
            workspace: WorkspaceId::new(),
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
        let mut c = credential("eu", PROJECT, TOKEN);
        if self.provider.snapshot_inventory {
            c.bind_external_id(&format!("eu:{PROJECT}"));
        }
        c
    }
    fn revoked(&self) -> Credential {
        credential("eu", PROJECT, "expired-fixture")
    }
    fn expected(&self) -> BTreeMap<String, BTreeSet<String>> {
        let mut expected = BTreeMap::from([(
            kinds::SERVER.into(),
            BTreeSet::from([ID.into(), SECOND.into()]),
        )]);
        if self.provider.snapshot_inventory {
            expected.insert(kinds::SNAPSHOT.into(), BTreeSet::from([ID.into()]));
        }
        expected
    }
    async fn rate_limit_next(&self, retry_after: Duration) {
        self.server.rate_limit_next(1, retry_after);
    }
    fn requests(&self) -> Vec<Recorded> {
        self.server.requests()
    }
}

#[tokio::test]
async fn read_only_conformance_including_expired_tokens_and_provider_backoff() {
    let f = Fixture::new().await;
    let report = run(&f).await.unwrap();
    assert_eq!((report.kinds, report.objects, report.pages), (1, 2, 1));
    assert!(
        !f.provider.connect_methods()[0]
            .scopes
            .contains("snapshot/get")
    );
    let c = f.credential();
    let cx = f.cx(&c);
    assert!(matches!(
        f.provider.list(&cx, kinds::SNAPSHOT, None).await,
        Err(AccountError::Unsupported(_))
    ));
    assert!(matches!(
        f.provider.describe(&cx, kinds::SNAPSHOT, ID, false).await,
        Err(AccountError::Unsupported(_))
    ));
    assert!(f.requests().iter().all(|r| r.method == "GET"
        && r.path.starts_with(ROOT)
        && !r.path.contains("/snapshot")
        && r.query.is_empty()
        && r.body.is_empty()));
}

#[tokio::test]
async fn opt_in_snapshot_inventory_uses_only_project_reads_and_keeps_native_units() {
    let f = Fixture::configured(true).await;
    let report = run(&f).await.unwrap();
    assert_eq!((report.kinds, report.objects, report.pages), (2, 3, 2));
    assert!(
        f.provider.connect_methods()[0]
            .scopes
            .contains("publicCloudProject:apiovh:snapshot/get")
    );
    let c = f.credential();
    let cx = f.cx(&c);
    let page = f.provider.list(&cx, kinds::SNAPSHOT, None).await.unwrap();
    let described = f
        .provider
        .describe(&cx, kinds::SNAPSHOT, ID, false)
        .await
        .unwrap();
    assert_eq!(described.object, page.objects[0]);
    assert_eq!(described.object.kind, kinds::SNAPSHOT);
    assert_eq!(described.object.name, format!("Snapshot {ID}"));
    assert_eq!(
        described.details,
        json!({
            "source_kind":"cloud.server", "status":"active", "region":"GRA11",
            "created_at":"2026-12-29T01:02:03Z", "size_gib":1.5, "min_disk_gb":20
        })
    );
    assert!(described.values.is_none());
    let output = serde_json::to_string(&page).unwrap();
    assert!(!output.contains(TOKEN) && !output.contains("forbidden"));

    f.server.answer(snapshots(
        json!([{"id":SECOND,"region":"EU-WEST-PAR","status":"saving"}]),
    ));
    let minimal = f.provider.list(&cx, kinds::SNAPSHOT, None).await.unwrap();
    assert_eq!(minimal.objects[0].facts.len(), 3);
    let allowed = [
        ROOT.into(),
        format!("{ROOT}/instance"),
        format!("{ROOT}/instance/{ID}"),
        format!("{ROOT}/snapshot"),
        format!("{ROOT}/snapshot/{ID}"),
    ];
    assert!(f.requests().iter().all(|r| r.method == "GET"
        && allowed.contains(&r.path)
        && r.query.is_empty()
        && r.body.is_empty()));
}

#[tokio::test]
async fn snapshots_require_verified_scope_and_refuse_values_pages_and_bad_ids_locally() {
    let f = Fixture::configured(true).await;
    let mut moved = credential("ca", PROJECT, TOKEN);
    let mut other = credential("eu", "22222222333344445555666666666666", TOKEN);
    for changed in [&mut moved, &mut other] {
        changed.bind_external_id(&format!("eu:{PROJECT}"));
    }
    for bad in [credential("eu", PROJECT, TOKEN), moved, other] {
        let cx = f.cx(&bad);
        assert!(matches!(
            f.provider.list(&cx, kinds::SNAPSHOT, None).await,
            Err(AccountError::Unauthorized(_))
        ));
        assert!(matches!(
            f.provider.describe(&cx, kinds::SNAPSHOT, ID, false).await,
            Err(AccountError::Unauthorized(_))
        ));
    }
    let c = f.credential();
    let cx = f.cx(&c);
    for id in ["../image", "{}", "", "00000000-0000-0000-0000-000000000000"] {
        assert!(matches!(
            f.provider.describe(&cx, kinds::SNAPSHOT, id, false).await,
            Err(AccountError::Invalid(_))
        ));
    }
    assert!(matches!(
        f.provider.describe(&cx, kinds::SNAPSHOT, ID, true).await,
        Err(AccountError::Unsupported(_))
    ));
    assert!(matches!(
        f.provider.list(&cx, kinds::SNAPSHOT, Some("next")).await,
        Err(AccountError::Unsupported(_))
    ));
    assert!(f.requests().is_empty());
}

#[tokio::test]
async fn malformed_or_incomplete_snapshot_data_fails_the_whole_inventory() {
    let f = Fixture::configured(true).await;
    let c = f.credential();
    let cx = f.cx(&c);
    for (field, bad) in [
        ("id", json!("../image")),
        ("projectId", json!("22222222333344445555666666666666")),
        ("region", json!(TOKEN)),
        ("region", json!("https://forbidden.invalid")),
        ("status", json!("unknown")),
        ("type", json!("backup")),
        ("creationDate", json!("2026-02-31T12:00:00Z")),
        ("size", json!(-1)),
        ("minDisk", json!(-1)),
    ] {
        let mut row = snapshot(SECOND);
        row[field] = bad;
        f.server.answer(snapshots(json!([snapshot(ID), row])));
        let error = f
            .provider
            .list(&cx, kinds::SNAPSHOT, None)
            .await
            .unwrap_err();
        assert!(matches!(error, AccountError::Invalid(_)));
        assert!(!error.to_string().contains(TOKEN));
    }
    let mut partial = snapshots(json!([]));
    partial
        .headers
        .insert("Link".into(), "</next>; rel=next".into());
    for bad in [
        partial,
        snapshots(json!([snapshot(ID), snapshot(ID)])),
        snapshots(Value::Null),
    ] {
        f.server.answer(bad);
        assert!(matches!(
            f.provider.list(&cx, kinds::SNAPSHOT, None).await,
            Err(AccountError::Invalid(_))
        ));
    }
    f.server.answer(Recording::get(
        &format!("{ROOT}/snapshot/{ID}"),
        "",
        snapshot(SECOND),
    ));
    assert!(matches!(
        f.provider.describe(&cx, kinds::SNAPSHOT, ID, false).await,
        Err(AccountError::Invalid(_))
    ));
}

#[tokio::test]
async fn a_denied_snapshot_read_stays_scoped_and_never_falls_back_to_images() {
    let f = Fixture::configured(true).await;
    let c = f.credential();
    let cx = f.cx(&c);
    let mut denied = snapshots(json!({"message":TOKEN}));
    denied.status = 403;
    f.server.answer(denied);
    assert_eq!(
        f.provider
            .list(&cx, kinds::SNAPSHOT, None)
            .await
            .unwrap_err(),
        AccountError::Forbidden {
            kind: kinds::SNAPSHOT.into()
        }
    );
    let mut missing = Recording::get(
        &format!("{ROOT}/snapshot/{ID}"),
        "",
        json!({"message":TOKEN}),
    );
    missing.status = 404;
    f.server.answer(missing);
    assert_eq!(
        f.provider
            .describe(&cx, kinds::SNAPSHOT, ID, false)
            .await
            .unwrap_err(),
        AccountError::NotFound
    );
    assert_eq!(f.requests().len(), 2);
}

#[tokio::test]
async fn changed_api_region_or_project_is_refused_before_any_request() {
    let f = Fixture::new().await;
    let other = "22222222333344445555666666666666";
    for mut changed in [
        credential("ca", PROJECT, TOKEN),
        credential("eu", other, TOKEN),
    ] {
        changed.bind_external_id(&format!("eu:{PROJECT}"));
        let cx = f.cx(&changed);
        for error in [
            f.provider.verify(&cx).await.unwrap_err(),
            f.provider.list(&cx, kinds::SERVER, None).await.unwrap_err(),
            f.provider
                .describe(&cx, kinds::SERVER, ID, false)
                .await
                .unwrap_err(),
        ] {
            assert!(matches!(error, AccountError::Unauthorized(_)));
            let text = error.to_string();
            assert!(!text.contains(PROJECT) && !text.contains(other) && !text.contains(TOKEN));
        }
    }
    assert!(f.requests().is_empty());
}

#[tokio::test]
async fn identity_requires_the_expected_active_project_and_survives_token_rotation() {
    let f = Fixture::new().await;
    let a = f.provider.verify(&f.cx(&f.credential())).await.unwrap();
    assert_eq!(a.external_id, format!("eu:{PROJECT}"));
    f.server.require_bearer("replacement-fixture");
    let mut renewed = credential("eu", PROJECT, "replacement-fixture");
    renewed.bind_external_id(&a.external_id);
    assert_eq!(a, f.provider.verify(&f.cx(&renewed)).await.unwrap());
    let other = credential("ca", PROJECT, "replacement-fixture");
    assert_ne!(
        a.external_id,
        f.provider.verify(&f.cx(&other)).await.unwrap().external_id
    );
    for response in [
        json!({"status":"ok"}),
        json!({"project_id":"22222222333344445555666666666666","status":"ok"}),
        json!({"project_id":PROJECT,"status":"suspended"}),
    ] {
        f.server.answer(Recording::get(ROOT, "", response));
        assert!(matches!(
            f.provider.verify(&f.cx(&renewed)).await,
            Err(AccountError::Invalid(_))
        ));
    }
    assert!(f.requests().iter().all(|r| r.path == ROOT));
}

#[tokio::test]
async fn inventory_and_adoption_omit_secrets_and_unsafe_ssh_defaults() {
    let f = Fixture::new().await;
    let cred = f.credential();
    let cx = f.cx(&cred);
    let list = f.provider.list(&cx, kinds::SERVER, None).await.unwrap();
    assert_eq!(list.objects[1].state.as_str(), "stopped");
    assert!(!serde_json::to_string(&list).unwrap().contains("forbidden"));
    let described = f
        .provider
        .describe(&cx, kinds::SERVER, ID, false)
        .await
        .unwrap();
    assert_eq!(described.object, list.objects[0]);
    assert_eq!(described.object.state.as_str(), "running");
    assert!(described.values.is_none());
    assert_eq!(
        described.details,
        json!({
            "status":"ACTIVE","region":"GRA11","zone":"zone1","image":"image1",
            "size":"b3-8","vcpus":2,"private_ipv4":"10.12.0.4","ipv4":"51.38.1.3","ipv6":"2001:41d0::1"
        })
    );
    f.server.answer(Recording::get(
        &format!("{ROOT}/instance/{ID}"),
        "",
        instance(SECOND, "ACTIVE"),
    ));
    assert!(matches!(
        f.provider.describe(&cx, kinds::SERVER, ID, false).await,
        Err(AccountError::Invalid(_))
    ));
}

#[tokio::test]
async fn invalid_identifiers_endpoints_and_pagination_make_no_requests() {
    let f = Fixture::new().await;
    for bad in [
        credential("other.invalid", PROJECT, TOKEN),
        credential("eu", "../other", TOKEN),
        credential("eu", PROJECT, "Bearer wrong"),
        credential("ca", PROJECT, ""),
    ] {
        assert!(f.provider.verify(&f.cx(&bad)).await.is_err());
        assert!(
            f.provider
                .list(&f.cx(&bad), kinds::SERVER, None)
                .await
                .is_err()
        );
    }
    let cred = f.credential();
    let cx = f.cx(&cred);
    for bad in [
        "../other",
        "123",
        "",
        "00000000-0000-0000-0000-000000000000",
    ] {
        assert!(
            f.provider
                .describe(&cx, kinds::SERVER, bad, false)
                .await
                .is_err()
        );
    }
    assert!(
        f.provider
            .list(&cx, kinds::SERVER, Some("2"))
            .await
            .is_err()
    );
    let elapsed = AccountCx {
        deadline: Instant::now(),
        ..cx
    };
    assert!(f.provider.verify(&elapsed).await.is_err());
    assert!(f.requests().is_empty());
}

#[tokio::test]
async fn incomplete_or_conflicting_lists_are_not_empty_successes() {
    let f = Fixture::new().await;
    let cred = f.credential();
    let cx = f.cx(&cred);
    let mut partial = listing(json!([]));
    partial
        .headers
        .insert("X-Pagination-Cursor-Next".into(), "more".into());
    for bad in [
        partial,
        listing(json!([instance(ID, "ACTIVE"), instance(ID, "STOPPED")])),
        listing(json!([{"id":"malformed"}])),
        listing(Value::Null),
    ] {
        f.server.answer(bad);
        assert!(matches!(
            f.provider.list(&cx, kinds::SERVER, None).await,
            Err(AccountError::Invalid(_))
        ));
    }
    f.server.answer(listing(json!([])));
    assert!(
        f.provider
            .list(&cx, kinds::SERVER, None)
            .await
            .unwrap()
            .objects
            .is_empty()
    );
}

#[tokio::test]
async fn no_redirect_or_echo_of_provider_errors() {
    let f = Fixture::new().await;
    let cred = f.credential();
    let cx = f.cx(&cred);
    let mut response = listing(json!({"message":TOKEN}));
    response.status = 307;
    response.headers.insert("Location".into(), "/1.0/me".into());
    f.server.answer(response.clone());
    assert!(matches!(
        f.provider.list(&cx, kinds::SERVER, None).await,
        Err(AccountError::Invalid(_))
    ));
    assert_eq!(f.requests().len(), 1);
    response.status = 403;
    f.server.answer(response);
    assert_eq!(
        f.provider.list(&cx, kinds::SERVER, None).await.unwrap_err(),
        AccountError::Forbidden {
            kind: kinds::SERVER.into()
        }
    );
}

#[test]
fn the_operator_opts_in_and_the_connection_can_select_only_a_known_region() {
    assert!(!settings(&Value::Null).unwrap().enabled);
    assert!(!settings(&json!({})).unwrap().enabled);
    let server_only = settings(&json!({"enabled":true})).unwrap();
    assert!(server_only.enabled && !server_only.snapshot_inventory);
    assert!(
        !settings(&json!({"snapshot_inventory":true}))
            .unwrap()
            .enabled
    );
    let both = settings(&json!({"enabled":true,"snapshot_inventory":true})).unwrap();
    assert!(both.enabled && both.snapshot_inventory);
    assert!(settings(&json!({"enabled":true,"snapshot_inventory":"true"})).is_err());
    assert!(settings(&json!({"enabled":true,"api_base":"https://other.invalid"})).is_err());
    for region in ["eu", "ca", "us"] {
        let c = credential(region, PROJECT, TOKEN);
        assert_eq!(
            scope(&c).unwrap().base,
            format!("https://api.{region}.ovhcloud.com")
        );
    }
}
