use super::*;

const VM: &str = "1024";
const VOLUME: &str = "fbe805e8-866b-11e6-96bf-000f53315a41";
const PATH: &str = "/v2/snapshots";
const FIRST: &str = "page=1&per_page=1";

fn vm() -> Value {
    json!({"id": VM, "resource_type":"droplet", "resource_id": 45, "size_gigabytes":2.34,
        "regions":["ams3","fra1"], "min_disk_size":25, "created_at":"2026-01-03T11:00:00Z",
        "name":"PRIVATE", "tags":["PRIVATE"], "link":"https://example.test/PRIVATE"})
}

fn volume() -> Value {
    json!({"id":VOLUME, "resource_type":"volume", "resource_id":"89bcc42f-85cf-11e6-a004-000f53315871",
        "created_at":{"PRIVATE":true}, "size_gigabytes":0.1008, "regions":["nyc1"]})
}

fn page() -> Value {
    json!({"snapshots":[vm()], "meta":{"total":2},
        "links":{"pages":{"next":"https://api.digitalocean.com/v2/snapshots?page=2&per_page=1"}}})
}

fn context(credential: &Credential) -> AccountCx<'_> {
    AccountCx {
        workspace: WorkspaceId::new(),
        connection: "acc_local",
        credential,
        deadline: Instant::now() + Duration::from_secs(8),
    }
}

async fn fixture(
    mut replies: Vec<Recording>,
    enabled: bool,
) -> (RecordingStandIn, Arc<DigitalOcean>) {
    replies.push(Recording::get(
        "/v2/account",
        "",
        json!({"account":{"uuid":"user","team":{"uuid":"team"}}}),
    ));
    let server = RecordingStandIn::start(replies).await.unwrap();
    server.require_bearer(GOOD);
    let cloud = DigitalOcean::new(server.url(), "linux", 1, None)
        .unwrap()
        .with_snapshot_inventory(enabled);
    (server, Arc::new(cloud))
}

#[tokio::test]
async fn disabled_or_unbound_and_changed_accounts_cannot_read_snapshots() {
    for enabled in [false, true] {
        let (server, cloud) = fixture(vec![], enabled).await;
        let account = account_provider(cloud.clone()).unwrap();
        assert_eq!(account.capabilities().contains(&kinds::SNAPSHOT), enabled);
        assert_eq!(
            account.connect_methods()[0]
                .scopes
                .contains("snapshot:read"),
            enabled
        );
        let mut credential = Credential::new().with("token", GOOD);
        assert!(
            account
                .list(&context(&credential), kinds::SNAPSHOT, None)
                .await
                .is_err()
        );
        assert!(server.requests().is_empty());
        credential.bind_external_id("user");
        let cx = context(&credential);
        let result = account.list(&cx, kinds::SNAPSHOT, None).await;
        assert!(
            account
                .describe(&cx, kinds::SNAPSHOT, VM, false)
                .await
                .is_err()
        );
        if enabled {
            assert!(matches!(result, Err(AccountError::Unauthorized(_))));
            assert_eq!(server.requests().len(), 2);
            assert!(server.requests().iter().all(|r| r.path == "/v2/account"));
        } else {
            assert!(matches!(result, Err(AccountError::Unsupported(_))));
            let token = Credentials::Token(GOOD.into());
            assert!(cloud.list(&token, kinds::SNAPSHOT, None).await.is_err());
            assert!(cloud.describe(&token, kinds::SNAPSHOT, VM).await.is_err());
            assert!(server.requests().is_empty());
        }
    }
}

#[tokio::test]
async fn mixed_sources_are_bound_on_every_page_and_detail_is_read_only() {
    let (server, cloud) = fixture(
        vec![
            Recording::get(PATH, FIRST, page()),
            Recording::get(
                PATH,
                "page=2&per_page=1",
                json!({"snapshots":[volume()], "meta":{"total":2}}),
            ),
            Recording::get(&format!("{PATH}/{VM}"), "", json!({"snapshot":vm()})),
            Recording::get(&format!("{PATH}/{VOLUME}"), "", json!({"snapshot":vm()})),
        ],
        true,
    )
    .await;
    let account = account_provider(cloud).unwrap();
    let mut credential = Credential::new().with("token", GOOD);
    credential.bind_external_id("team");
    let cx = context(&credential);
    assert_eq!(account.inventory_read_cost(kinds::SERVER, None), 1);
    assert_eq!(account.inventory_read_cost(kinds::SNAPSHOT, None), 2);
    let first = account.list(&cx, kinds::SNAPSHOT, None).await.unwrap();
    assert_eq!(first.calls, 2);
    let item = &first.objects[0];
    assert_eq!(item.name, "Snapshot 1024");
    assert!(item.tags.is_empty() && item.links.is_empty());
    assert_eq!(
        json!(item.facts),
        json!({"source_kind":"cloud.server","source_id":"45","size_gb":2.34,
        "regions":["ams3","fra1"],"min_disk_gb":25,"created_at":"2026-01-03T11:00:00Z"})
    );
    let second = account
        .list(&cx, kinds::SNAPSHOT, first.next.as_deref())
        .await
        .unwrap();
    assert_eq!(second.calls, 2);
    assert!(second.next.is_none());
    assert_eq!(second.objects[0].native_id, VOLUME);
    assert_eq!(second.objects[0].facts["source_kind"], "cloud.volume");
    assert_eq!(
        second.objects[0].facts["source_id"],
        volume()["resource_id"]
    );
    assert_eq!(second.objects[0].facts["size_gb"], 0.1008);
    assert!(!second.objects[0].facts.contains_key("created_at"));
    let detail = account
        .describe(&cx, kinds::SNAPSHOT, VM, false)
        .await
        .unwrap();
    assert_eq!(detail.details, json!(item.facts));
    assert!(detail.values.is_none());
    assert!(matches!(
        account.describe(&cx, kinds::SNAPSHOT, VOLUME, false).await,
        Err(AccountError::Invalid(_))
    ));
    assert!(matches!(
        account.describe(&cx, kinds::SNAPSHOT, VM, true).await,
        Err(AccountError::Unsupported(_))
    ));
    let requests = server.requests();
    assert_eq!(requests.len(), 8);
    assert!(requests.iter().all(|r| r.method == "GET"));
    assert!(
        requests
            .as_chunks::<2>()
            .0
            .iter()
            .all(|pair| pair[0].path == "/v2/account" && pair[1].path.starts_with(PATH))
    );
}

#[tokio::test]
async fn partial_or_inconsistent_pages_never_count_as_an_empty_scan() {
    let token = Credentials::Token(GOOD.into());
    for (field, value) in [
        ("/snapshots", Value::Null),
        ("/snapshots", json!([])),
        ("/snapshots/0/id", json!("../x")),
        ("/snapshots/0/resource_type", json!("volume")),
        ("/snapshots/0/resource_id", json!("other")),
        ("/meta/total", json!(1)),
        ("/meta/total", json!("2")),
        ("/links", json!({})),
        (
            "/links/pages/next",
            json!("https://example.test/v2/snapshots?page=3"),
        ),
        (
            "/links/pages/next",
            json!("https://example.test/v2/snapshots?page=2&page=2"),
        ),
    ] {
        let mut body = page();
        *body.pointer_mut(field).unwrap() = value;
        let (_server, cloud) = fixture(vec![Recording::get(PATH, FIRST, body)], true).await;
        let answer = cloud.list(&token, kinds::SNAPSHOT, None).await;
        assert!(
            matches!(answer, Err(CloudError::Invalid(_))),
            "{field} {answer:?}"
        );
    }
    let (server, cloud) = fixture(
        vec![
            Recording::get(
                PATH,
                "page=2&per_page=1",
                json!({"snapshots":[volume()], "meta":{"total":2}}),
            ),
            Recording::get(PATH, FIRST, json!({"snapshots":[], "meta":{"total":0}})),
        ],
        true,
    )
    .await;
    assert!(
        cloud
            .list(&token, kinds::SNAPSHOT, None)
            .await
            .unwrap()
            .objects
            .is_empty()
    );
    assert!(
        cloud
            .list(&token, kinds::SNAPSHOT, Some("2:3"))
            .await
            .is_err()
    );
    for invalid in ["", "0", "0:1", "3:2", "1:2", "../path"] {
        assert!(
            cloud
                .list(&token, kinds::SNAPSHOT, Some(invalid))
                .await
                .is_err()
        );
        assert!(
            cloud
                .describe(&token, kinds::SNAPSHOT, invalid)
                .await
                .is_err()
        );
    }
    assert_eq!(server.requests().len(), 2);
}

#[tokio::test]
async fn snapshot_errors_keep_retry_and_scope_without_upstream_messages() {
    for status in [401, 403, 429, 503] {
        let mut reply = Recording::get(PATH, FIRST, json!({"message":"PRIVATE"}));
        reply.status = status;
        reply.headers.insert("retry-after".into(), "17".into());
        let (_server, cloud) = fixture(vec![reply], true).await;
        let account = account_provider(cloud).unwrap();
        let mut credential = Credential::new().with("token", GOOD);
        credential.bind_external_id("team");
        let error = account
            .list(&context(&credential), kinds::SNAPSHOT, None)
            .await
            .unwrap_err();
        assert!(!error.to_string().contains("PRIVATE"));
        match status {
            401 => assert!(matches!(error, AccountError::Unauthorized(_))),
            403 => {
                assert!(matches!(error, AccountError::Forbidden {kind} if kind==kinds::SNAPSHOT));
            }
            429 => assert!(
                matches!(error, AccountError::RateLimited {retry_after:Some(wait)} if wait==Duration::from_secs(17))
            ),
            _ => assert!(matches!(error, AccountError::Transient(_))),
        }
    }
}
