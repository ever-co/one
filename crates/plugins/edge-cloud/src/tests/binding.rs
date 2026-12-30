//! A signed release reaches the real enrollment-pinned link router through
//! the approval, traffic and ledger controller. The peer simulates execution
//! with its own enrolled key. The provider and invocation source are fixtures.
use super::{CredentialLender, EdgeSession, Outcome, UploadPlan, WRITE, World, setup};
use crate::{GatewayObserver, PrivateProbe};
use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode},
};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use ever_one_app_gateway_api::{
    Access, AppRef, AppRoute, AppSignIn, AppUpstream, Form, GatewayControls, GatewayMode,
    GatewayWish, Place, fake::FakeGateway,
};
use ever_one_app_gateway_core::{
    LINK_FIELD, LinkField, LinkRequest, link_body, link_nonce, probe::Claims,
};
use ever_one_app_gateway_link::{LinkApi, probe::ProbeHub};
use ever_one_crypto::es256::Es256Signer;
use ever_one_edge_cloud_api::PrivateRollout;
use serde_json::{Value, json};
use std::{sync::Arc, time::Duration};
use tower::ServiceExt as _;

const HOST: &str = "control.example.com";
const AUDIENCE: &str = "https://control.example.com";
const BASE: &str = "/v1/app-gateway/link";
const GATE: &str = "gtw_notes";
const NOW: u64 = 1_798_000_000;
pub(super) const VERSION: &str = "44444444-aaaa-bbbb-cccc-abcdef012345";
pub(super) const STAGE: &str = "55555555-aaaa-bbbb-cccc-abcdef012345";
pub(super) const LIVE: &str = "66666666-aaaa-bbbb-cccc-abcdef012345";

fn observer(p: &UploadPlan, control: &Es256Signer) -> GatewayObserver {
    let signer = Arc::new(Es256Signer::generate().unwrap().1);
    let wish = GatewayWish {
        gateway: GATE.into(),
        workspace: p.workspace,
        target: p.target.clone(),
        home_host: "home.example.com".into(),
        form: Form::Worker,
        place: Place::Yours,
        mode: GatewayMode::On,
        digest: super::digest('a'),
        policy_key: signer.public().jwk(""),
    };
    let route = AppRoute {
        app: AppRef {
            workspace: p.workspace,
            app: "app_paper".into(),
            environment: p.environment.clone(),
        },
        target: p.target.clone(),
        resource: Some(p.resource.clone()),
        host: "paper.example.com".into(),
        upstream: AppUpstream::Binding(p.binding.clone()),
        access: Access::default(),
        rights: vec![],
        sign_in: AppSignIn::default(),
        closed_paths: vec![],
        check_paths: vec!["/health".into()],
    };
    GatewayObserver {
        hub: ProbeHub::with_clock(Arc::new(|| NOW)),
        signer,
        wish,
        owner: "cp_one".into(),
        key: control.public().thumbprint(),
        policy: 3,
        route,
        health: "/health".into(),
        gateway: p.gateway.clone(),
        gateway_version: p.gateway_version.clone(),
    }
}

fn install(world: &World, control: &Es256Signer) -> Router {
    let mut facts = world.facts.lock().unwrap();
    let p = &mut facts.plan;
    p.gateway_version = "22222222-aaaa-bbbb-cccc-abcdef012345".into();
    p.version = "11111111-aaaa-bbbb-cccc-abcdef012345".into();
    p.deployment = "33333333-aaaa-bbbb-cccc-abcdef012345".into();
    let mut gate = observer(p, control);
    p.rollout = Some(PrivateRollout {
        route: gate.route.app.app.clone(),
        release_id: world.subject.release_id.clone(),
        previous_release: "old".into(),
        gateway_pin: gate.pin().unwrap(),
    });
    let fake = FakeGateway::new();
    let controls = GatewayControls::new();
    fake.install_control(&controls).unwrap();
    fake.give_control_key(
        GATE,
        &gate.key,
        control.public().jwk(&gate.key).as_object().unwrap().clone(),
    );
    let api = LinkApi::new(controls, AUDIENCE)
        .unwrap()
        .with_probes(gate.hub.clone())
        .with_clock(Arc::new(|| NOW));
    gate.validate("cp_one", p).unwrap();
    assert!(gate.validate("cp_other", p).is_err());
    gate.policy += 1;
    assert!(gate.validate("cp_one", p).is_err());
    gate.policy -= 1;
    let mut other = p.clone();
    other.binding = "APP_OTHER".into();
    assert!(gate.validate("cp_one", &other).is_err());
    assert!(world.binding.set(gate).is_ok());
    Router::new().nest(BASE, api.router())
}

async fn send(
    router: &Router,
    control: &Es256Signer,
    seq: u128,
    report: Option<Value>,
) -> (StatusCode, Vec<u8>) {
    let (method, target, bytes) = match report {
        Some(body) => (
            "POST",
            format!("{BASE}/probe"),
            serde_json::to_vec(&body).unwrap(),
        ),
        None => ("GET", format!("{BASE}/policy?after=3"), vec![]),
    };
    let key = control.public().thumbprint();
    let nonce = link_nonce(&seq.to_be_bytes());
    let body = link_body(&bytes);
    let signed = LinkRequest {
        gateway: GATE,
        key: &key,
        audience: AUDIENCE,
        method,
        target: &target,
        time: NOW,
        nonce: &nonce,
        body: &body,
    };
    let signature = control.sign(signed.text().unwrap().as_bytes()).unwrap();
    let field = LinkField {
        gateway: GATE.into(),
        key,
        time: NOW,
        nonce,
        body,
        signature: signature.to_vec(),
    };
    let request = Request::builder()
        .method(method)
        .uri(target)
        .header("host", HOST)
        .header(LINK_FIELD, field.value())
        .body(Body::from(bytes))
        .unwrap();
    let response = router.clone().oneshot(request).await.unwrap();
    (
        response.status(),
        to_bytes(response.into_body(), 65536)
            .await
            .unwrap()
            .to_vec(),
    )
}

async fn peer(
    router: &Router,
    control: &Es256Signer,
    world: &World,
    plan: &UploadPlan,
    leak: bool,
) -> Vec<String> {
    let gate = world.binding.get().unwrap();
    let mut seq = 0_u128;
    let mut ids = Vec::new();
    for (stage, signed_in) in [(true, false), (true, true), (false, false), (false, true)] {
        let token = loop {
            seq += 1;
            let (status, bytes) = send(router, control, seq, None).await;
            if status == StatusCode::NO_CONTENT {
                tokio::time::sleep(Duration::from_millis(5)).await;
                continue;
            }
            assert_eq!(status, StatusCode::OK);
            let order: Value = serde_json::from_slice(&bytes).unwrap();
            break order["probe"].as_str().unwrap().to_string();
        };
        let (input, sig) = token.rsplit_once('.').unwrap();
        assert!(
            gate.signer
                .public()
                .verifies(input.as_bytes(), &URL_SAFE_NO_PAD.decode(sig).unwrap())
        );
        let claims: Claims = serde_json::from_slice(
            &URL_SAFE_NO_PAD
                .decode(input.split_once('.').unwrap().1)
                .unwrap(),
        )
        .unwrap();
        assert!(claims.permits(ever_one_app_gateway_core::Reach::Edge, NOW));
        assert_eq!(claims.path, "/health");
        assert_eq!(claims.signed_in, signed_in);
        assert_eq!(claims.stage.version, plan.release);
        let edge = claims.stage.edge.unwrap();
        assert_eq!(edge.plan, plan.hash().unwrap());
        assert_eq!(edge.staged, stage);
        assert_eq!(edge.deployment, if stage { STAGE } else { LIVE });
        assert_eq!(edge.version, VERSION);
        if signed_in {
            ids.push(claims.jti);
        }
        let body = json!({"gateway":GATE,"program":gate.wish.digest,"policy":3,
            "receipt":{"id":link_body(token.as_bytes()),"result":{
                "outcome":"response","status":if signed_in||leak{200}else{401},
                "milliseconds":3,"body_sha256":"a".repeat(64)}}});
        seq += 1;
        assert_eq!(
            send(router, control, seq, Some(body)).await.0,
            StatusCode::NO_CONTENT
        );
        if leak {
            break;
        }
    }
    ids
}

#[tokio::test]
#[ignore = "requires ONE_EDGE_TEST_SOCKET on an isolated PostgreSQL instance"]
async fn release_uses_four_enrolled_orders_or_stops_at_anonymous_access() {
    for leak in [true, false] {
        let (world, _) = setup().await;
        sqlx::query("UPDATE meta SET value='cp_one' WHERE key='control_plane'")
            .execute(&world.customer)
            .await
            .unwrap();
        let control = Es256Signer::generate().unwrap().1;
        let router = install(&world, &control);
        let controller = world.controller().await;
        let plan = world.approved(&controller).await;
        let lender = CredentialLender::new();
        lender.install(world.clone()).unwrap();
        let edge = lender.bound_to("edge-cloud").unwrap();
        let session = EdgeSession::open(&*world, &edge, &world.person, &controller, &plan, WRITE)
            .await
            .unwrap();
        let deploy = session.deploy(world.artifact.edge_package(&plan).unwrap());
        let (result, ids) = tokio::time::timeout(Duration::from_secs(8), async {
            tokio::join!(deploy, peer(&router, &control, &world, &plan, leak))
        })
        .await
        .unwrap();
        let outcome = controller
            .outcome(&world.person, &plan.hash().unwrap())
            .await
            .unwrap();
        if leak {
            assert!(result.is_err());
            assert_eq!(outcome, Outcome::Unknown);
            assert_eq!(world.changes.lock().unwrap().len(), 1);
            assert!(ids.is_empty());
        } else {
            assert_eq!(outcome, Outcome::Active(result.unwrap()));
            assert_eq!(ids.len(), 2);
            assert_ne!(ids[0], ids[1]);
            assert_eq!(world.changes.lock().unwrap().len(), 2);
        }
        assert_eq!(*world.reads.lock().unwrap(), ids);
    }
}
