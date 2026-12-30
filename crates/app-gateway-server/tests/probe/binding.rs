//! Exercise the shared decision engine. The server harness never contacts
//! an edge account and cannot resolve a binding as a host or socket.
use super::{
    AppUpstream, Db, Decision, Event, Form, ProbeHub, Reach, Release, Upstream, link_nonce, run,
    running,
};
use ever_one_app_gateway_core::probe::EdgeTarget;
use serde_json::json;

both!(private_binding);

fn edge(staged: bool) -> EdgeTarget {
    EdgeTarget {
        plan: format!("sha256:{}", "a".repeat(64)),
        version: "44444444-aaaa-bbbb-cccc-abcdef012345".into(),
        deployment: "55555555-aaaa-bbbb-cccc-abcdef012345".into(),
        gateway_version: "22222222-aaaa-bbbb-cccc-abcdef012345".into(),
        script: "notes-private".into(),
        staged,
    }
}

fn invalid_targets() -> [Option<EdgeTarget>; 6] {
    [
        None,
        Some(EdgeTarget {
            script: "notes,other".into(),
            ..edge(true)
        }),
        Some(EdgeTarget {
            version: "requested".into(),
            ..edge(true)
        }),
        Some(EdgeTarget {
            gateway_version: String::new(),
            ..edge(true)
        }),
        Some(EdgeTarget {
            deployment: String::new(),
            ..edge(true)
        }),
        Some(EdgeTarget {
            plan: "unapproved".into(),
            ..edge(true)
        }),
    ]
}

async fn private_binding(db: Db) {
    let release = Release::new();
    let gateway = release.shell(db.store.clone(), Reach::Edge);
    let mut claims = release.claims();
    let now = 1_797_667_200_000;
    claims.iat = now / 1000;
    claims.exp = claims.iat + 60;
    claims.stage.to = Upstream::Binding("NOTES_1".into());
    claims.stage.edge = Some(edge(true));
    let order = |c: &super::Claims| release.order(c, &release.signer);
    run(&gateway, Event::Timer, now).await;
    assert!(matches!(
        run(&gateway, order(&claims), now).await,
        Decision::End { .. }
    ));
    let mut document = running::document(1, 8080, "active");
    document["workspace"] = json!(claims.stage.workspace);
    document["apps"][0]["checkPaths"] = json!(["/health.json"]);
    document["apps"][0]["route"] = json!({"binding":"NOTES_1"});
    let (offer, mut parts) = running::ControlPlane::offer_with(&release.signer, &document);
    let took = gateway
        .event(Event::Policy(offer), now, &mut parts)
        .await
        .expect("policy");
    assert!(matches!(took, Decision::PolicyTaken { .. }), "{took:?}");
    let mut wrong = claims.clone();
    wrong.stage.to = Upstream::Binding("OTHER".into());
    assert!(matches!(
        run(&gateway, order(&wrong), now).await,
        Decision::End { .. }
    ));
    for target in invalid_targets() {
        let mut bad = claims.clone();
        bad.stage.edge = target;
        assert!(matches!(
            run(&gateway, order(&bad), now).await,
            Decision::End { .. }
        ));
    }

    for staged in [true, false] {
        claims.jti = link_nonce(&[u8::from(staged); 16]);
        claims.stage.edge = Some(edge(staged));
        let Decision::Forward(request) = run(&gateway, order(&claims), now).await else {
            panic!("approved binding refused");
        };
        assert_eq!(request.to, claims.stage.to);
        assert_eq!(request.path, claims.path);
        assert!(request.query.is_none());
        let header = |name| {
            request
                .fields
                .iter()
                .filter(|(k, _)| k == name)
                .map(|(_, v)| v.text().expect("text header"))
                .collect::<Vec<_>>()
        };
        assert_eq!(header("X-Ever-Probe-Id"), [claims.jti.as_str()]);
        assert_eq!(header("X-Ever-Identity").len(), 1);
        let selector = header("Cloudflare-Workers-Version-Overrides");
        if staged {
            assert_eq!(
                selector,
                ["notes-private=\"44444444-aaaa-bbbb-cccc-abcdef012345\""]
            );
        } else {
            assert!(selector.is_empty());
        }
        assert!(matches!(
            run(&gateway, order(&claims), now).await,
            Decision::End { .. }
        ));
    }

    claims.signed_in = false;
    claims.jti = link_nonce(&[2; 16]);
    assert!(
        matches!(run(&gateway, order(&claims), now).await, Decision::Answer(reply)
            if matches!(reply.status, 401 | 403))
    );
    assert_eq!(db.count("gtw_once").await, 3);
    check_visitor(&db, &gateway, now).await;
    db.done().await;
}

async fn check_visitor(db: &Db, gateway: &super::Shell, now: u64) {
    use ever_one_app_gateway_core::{Head, Peer};
    let session = running::signed_in_at(&db.store, "ses_worker", now).await;
    let visitor = Event::Request(Head {
        method: "GET".into(),
        host: "notes.example.com".into(),
        path: "/health.json".into(),
        query: None,
        fields: vec![
            ("Cookie".into(), running::cookie(&session).into()),
            ("x-Ever-Probe-Id".into(), "client".into()),
            (
                "Cloudflare-Workers-Version-Overrides".into(),
                "client".into(),
            ),
            ("Cloudflare-Workers-Version-Key".into(), "client".into()),
        ],
        peer: Peer::Address("203.0.113.7".into()),
    });
    let Decision::Forward(request) = run(gateway, visitor, now).await else {
        panic!("ordinary signed-in visitor refused");
    };
    assert!(
        !request
            .fields
            .iter()
            .any(|(_, v)| v.text() == Some("client"))
    );
}

#[test]
fn edge_binding_always_needs_a_confirmed_enrollment() {
    let mut release = Release::new();
    let hub = ProbeHub::default();
    let bind = |r: &Release, key: &str, policy| {
        hub.bind_edge_at(
            r.approval(),
            r.signer.clone(),
            key.into(),
            policy,
            edge(true),
        )
    };
    assert!(bind(&release, "key", 1).is_err());
    release.wish.form = Form::Worker;
    assert!(bind(&release, "key", 1).is_err());
    release.route.upstream = AppUpstream::Binding("NOTES_1".into());
    assert!(bind(&release, "", 1).is_err());
    assert!(bind(&release, "key", 0).is_err());
    assert!(
        hub.bind(release.approval(), release.signer.clone())
            .is_err()
    );
    assert!(bind(&release, "key", 1).is_ok());
    release.route.access.default = ever_one_app_gateway_api::DefaultAccess::Public;
    assert!(bind(&release, "key", 1).is_err());
}
