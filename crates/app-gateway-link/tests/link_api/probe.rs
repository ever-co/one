//! Exercise the public link router with signed messages and a real pending
//! probe. No result or installation is synthesized in the hub.
use super::*;
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use ever_one_app_gateway_api::{
    Access, AppRef, AppRoute, AppSignIn, AppUpstream, Form, GatewayMode, GatewayWish, Place,
    ProbeCall, ProbeMethod,
};
use ever_one_app_gateway_core::probe::{Claims, EdgeTarget};
use ever_one_app_gateway_link::probe::{ApprovedStage, ProbeHub};
use ever_one_core::WorkspaceId;

async fn post_proof(router: &Router, gateway: &Gateway, proof: &Value, nonce: u8) -> StatusCode {
    let ask = Ask {
        target: format!("{BASE}/probe"),
        ..Ask::report(proof, nonce)
    };
    send(router, ask.request(&ask.field(gateway))).await.status
}

#[tokio::test]
async fn only_the_current_private_check_can_be_answered_and_never_through_reports() {
    exchange(false).await;
}

#[tokio::test]
async fn the_signed_worker_order_and_receipt_share_one_invocation_id() {
    exchange(true).await;
}

async fn exchange(worker: bool) {
    let gateway = Gateway::new("gtw_1");
    let other_key = Gateway::new(gateway.id);
    let fake = FakeGateway::new();
    for g in [&gateway, &other_key] {
        fake.give_control_key(g.id, &g.key, g.jwk());
    }
    let controls = GatewayControls::new();
    fake.install_control(&controls).expect("control slot");
    let hub = ProbeHub::with_clock(Arc::new(|| NOW));
    let api = LinkApi::new(controls, AUDIENCE)
        .expect("origin")
        .with_probes(hub.clone())
        .with_clock(Arc::new(|| NOW));
    let router = Router::new().nest(BASE, api.router());
    let workspace = WorkspaceId::new();
    let signer = Arc::new(Es256Signer::generate().expect("policy key").1);
    let wish = GatewayWish {
        gateway: gateway.id.into(),
        workspace,
        target: "tgt_local".into(),
        home_host: "apps.example.com".into(),
        form: if worker { Form::Worker } else { Form::Server },
        place: Place::Yours,
        mode: GatewayMode::On,
        digest: digest(1),
        policy_key: signer.public().jwk(""),
    };
    let route = AppRoute {
        app: AppRef {
            workspace,
            app: "app_notes".into(),
            environment: "production".into(),
        },
        target: wish.target.clone(),
        resource: Some("res_notes".into()),
        host: "notes.example.com".into(),
        upstream: if worker {
            AppUpstream::Binding("APP_NOTES".into())
        } else {
            AppUpstream::Port(8080)
        },
        access: Access::default(),
        rights: vec![],
        sign_in: AppSignIn::default(),
        closed_paths: vec![],
        check_paths: vec!["/health.json".into()],
    };
    let approved = ApprovedStage {
        wish: &wish,
        owner: "cp_test",
        version: &digest(2),
        route: &route,
    };
    let target = EdgeTarget {
        plan: digest(3),
        deployment: "55555555-aaaa-bbbb-cccc-abcdef012345".into(),
        script: "notes-private".into(),
        version: "44444444-aaaa-bbbb-cccc-abcdef012345".into(),
        gateway_version: "22222222-aaaa-bbbb-cccc-abcdef012345".into(),
        staged: true,
    };
    let call = ProbeCall {
        app: route.app.clone(),
        version: digest(2),
        method: ProbeMethod::Get,
        signed_in: true,
        path: "/health.json".into(),
    };
    let answer = async {
        if worker {
            let probe = hub
                .bind_edge_at(
                    approved,
                    signer.clone(),
                    gateway.key.clone(),
                    3,
                    target.clone(),
                )
                .expect("pinned worker");
            let reply = probe.call(&call).await.expect("validated receipt");
            assert_eq!(reply.issued_at, NOW);
            (reply.result, Some(reply.id))
        } else {
            let probe = hub
                .bind_at(approved, signer.clone(), gateway.key.clone(), 3)
                .expect("pinned");
            (probe.call(&call).await.expect("validated receipt"), None)
        }
    };
    tokio::pin!(answer);
    // Poll into the pending queue before the gateway's question.
    assert!(
        tokio::time::timeout(Duration::from_millis(5), &mut answer)
            .await
            .is_err()
    );
    for (g, after, nonce) in [(&other_key, 3, 10), (&gateway, 2, 11)] {
        let ask = Ask::get(&format!("policy?after={after}"), nonce);
        assert_eq!(
            send(&router, ask.request(&ask.field(g))).await.status,
            StatusCode::NO_CONTENT
        );
    }
    let ask = Ask::get("policy?after=3", 12);
    let response = send(&router, ask.request(&ask.field(&gateway))).await;
    assert_eq!(response.status, StatusCode::OK);
    let order: Value = serde_json::from_slice(&response.body).expect("order");
    let token = order["probe"].as_str().expect("signed order");
    let (input, sig) = token.rsplit_once('.').expect("signature");
    assert!(signer.public().verifies(
        input.as_bytes(),
        &URL_SAFE_NO_PAD.decode(sig).expect("signature bytes")
    ));
    let payload = input.split_once('.').expect("payload").1;
    let claims: Claims =
        serde_json::from_slice(&URL_SAFE_NO_PAD.decode(payload).expect("bytes")).expect("claims");
    let reach = if worker {
        ever_one_app_gateway_core::Reach::Edge
    } else {
        ever_one_app_gateway_core::Reach::Node
    };
    assert!(claims.permits(reach, NOW));
    if worker {
        assert_eq!(json!(claims.stage.edge), json!(target));
    } else {
        assert!(claims.stage.edge.is_none());
    }
    let id = link_body(token.as_bytes());
    let receipt = json!({"id":id,"result":{"outcome":"response","status":200,
        "milliseconds":90,"body_sha256":"a".repeat(64)}});
    let proof = json!({"gateway":gateway.id,"program":wish.digest,"policy":3,"receipt":receipt});

    // Even the correct observation on the old channel cannot release
    // the promotion or burn the dedicated receipt.
    let report = Ask::report(
        &json!({"gateway":gateway.id, "number":1,
        "program":{"digest":wish.digest},"probe":receipt}),
        13,
    );
    assert_eq!(
        send(&router, report.request(&report.field(&gateway)))
            .await
            .status,
        StatusCode::NO_CONTENT
    );
    let reports = fake.link_reports();
    assert_eq!(reports.len(), 1);
    assert!(reports.iter().all(|(_, _, r)| r.get("probe").is_none()));
    let mut changed = proof.clone();
    changed["policy"] = json!(4);
    assert_eq!(
        post_proof(&router, &gateway, &changed, 14).await,
        StatusCode::CONFLICT
    );
    assert_eq!(
        post_proof(&router, &other_key, &proof, 15).await,
        StatusCode::CONFLICT
    );
    let mut wrong = proof.clone();
    wrong["program"] = json!(digest(9));
    assert_eq!(
        post_proof(&router, &gateway, &wrong, 16).await,
        StatusCode::CONFLICT
    );
    wrong["program"] = json!(format!("sha256:{}", "A".repeat(64)));
    assert_eq!(
        post_proof(&router, &gateway, &wrong, 17).await,
        StatusCode::UNAUTHORIZED
    );
    wrong = proof.clone();
    wrong["receipt"]["result"]["body"] = json!("never accepted");
    assert_eq!(
        post_proof(&router, &gateway, &wrong, 18).await,
        StatusCode::UNAUTHORIZED
    );
    wrong = proof.clone();
    wrong["receipt"]["id"] = json!(link_body(b"stale order"));
    assert_eq!(
        post_proof(&router, &gateway, &wrong, 19).await,
        StatusCode::CONFLICT
    );
    let mut forged = Ask::report(&proof, 20);
    let signature = forged.field(&gateway);
    forged.target = format!("{BASE}/probe");
    assert_eq!(
        send(&router, forged.request(&signature)).await.status,
        StatusCode::UNAUTHORIZED
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(5), &mut answer)
            .await
            .is_err()
    );
    assert_eq!(
        post_proof(&router, &gateway, &proof, 21).await,
        StatusCode::NO_CONTENT
    );
    let (result, observed) = answer.await;
    assert_eq!(result.status, 200);
    assert_eq!(observed, worker.then_some(claims.jti));
    assert_eq!(
        post_proof(&router, &gateway, &proof, 21).await,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        post_proof(&router, &gateway, &proof, 22).await,
        StatusCode::CONFLICT
    );
    assert_eq!(fake.link_reports().len(), 1);
}
