//! Real link signatures, local HTTP over the gateway's inner socket and
//! durable one-use decisions on both store engines.

#![allow(
    clippy::expect_used,
    clippy::panic,
    clippy::print_stderr,
    reason = "assertions and database skip notices in tests"
)]

use std::sync::Arc;

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use ever_one_app_gateway_api::{
    Access, AppRef, AppRoute, AppSignIn, AppUpstream, Form, GatewayMode, GatewayWish, Place,
    ProbeCall, ProbeMethod,
};
use ever_one_app_gateway_core::{
    Decision, Entry, Event, Pin, Profile, Reach, Settings, Upstream, link_nonce,
    probe::{Claims, Order, Stage},
};
use ever_one_app_gateway_link::probe::{ApprovedStage, ProbeHub};
use ever_one_app_gateway_server::{
    serve::system_clock,
    shell::{Nothing, Shell},
    store::Store,
    vault::Vault,
};
use ever_one_core::WorkspaceId;
use ever_one_crypto::es256::Es256Signer;

#[macro_use]
mod common;
use common::Db;
#[path = "probe/binding.rs"]
mod binding;
mod running;

#[cfg(unix)]
#[path = "probe/inner.rs"]
mod inner;

fn key() -> Arc<Es256Signer> {
    Arc::new(Es256Signer::generate().expect("test key").1)
}

struct Release {
    signer: Arc<Es256Signer>,
    wish: GatewayWish,
    route: AppRoute,
    version: String,
}

impl Release {
    fn new() -> Self {
        let signer = key();
        let workspace = WorkspaceId::new();
        let wish = GatewayWish {
            gateway: "gtw_1".into(),
            workspace,
            target: "tgt_local".into(),
            home_host: "apps.example.com".into(),
            form: Form::Server,
            place: Place::Yours,
            mode: GatewayMode::On,
            digest: format!("sha256:{}", "a".repeat(64)),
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
            upstream: AppUpstream::Port(8080),
            access: Access::default(),
            rights: vec![],
            sign_in: AppSignIn::default(),
            closed_paths: vec!["/internal".into()],
            check_paths: vec!["/health.json".into(), "/check".into()],
        };
        Self {
            signer,
            wish,
            route,
            version: format!("sha256:{}", "c".repeat(64)),
        }
    }

    fn approval(&self) -> ApprovedStage<'_> {
        ApprovedStage {
            wish: &self.wish,
            owner: "cp_one",
            version: &self.version,
            route: &self.route,
        }
    }

    fn shell(&self, store: Store, reach: Reach) -> Arc<Shell> {
        let mut key = serde_json::Map::new();
        for field in ["kty", "crv", "x", "y"] {
            key.insert(field.into(), self.wish.policy_key[field].clone());
        }
        let settings = Settings {
            gateway: self.wish.gateway.clone(),
            workspace: format!("wks_{}", self.wish.workspace),
            pin: Pin {
                key,
                owner: "cp_one".into(),
            },
            home: self.wish.home_host.clone(),
            profile: Profile::Web,
            entry: Entry::default(),
            reach,
        };
        let line = format!("k1 {}\n", URL_SAFE_NO_PAD.encode([7_u8; 32]));
        let vault = Vault::read("gtw_1", &line).expect("local vault");
        Arc::new(Shell::new(settings, store, vault))
    }

    fn call(&self) -> ProbeCall {
        ProbeCall {
            app: self.route.app.clone(),
            version: self.version.clone(),
            method: ProbeMethod::Get,
            signed_in: true,
            path: "/health.json".into(),
        }
    }

    fn claims(&self) -> Claims {
        let iat = system_clock()() / 1000;
        Claims {
            kind: "service".into(),
            aud: "app:app_notes:production".into(),
            stage: Stage {
                owner: "cp_one".into(),
                gateway: self.wish.gateway.clone(),
                program: self.wish.digest.clone(),
                workspace: format!("wks_{}", self.wish.workspace),
                app: self.route.app.app.clone(),
                environment: self.route.app.environment.clone(),
                host: self.route.host.clone(),
                version: self.version.clone(),
                to: Upstream::Port(8080),
                edge: None,
                checks: self.route.check_paths.clone(),
                closed: self.route.closed_paths.clone(),
            },
            method: "GET".into(),
            path: "/health.json".into(),
            signed_in: true,
            jti: link_nonce(&[8; 16]),
            iat,
            exp: iat + 60,
        }
    }

    fn order(&self, claims: &Claims, signer: &Es256Signer) -> Event {
        let input = claims.signing_input().expect("signable order");
        let signature = signer.sign(input.as_bytes()).expect("test order");
        let token = format!("{input}.{}", URL_SAFE_NO_PAD.encode(signature));
        Event::Probe(Box::new(Order::new(token, self.wish.digest.clone())))
    }
}

both!(
    signed_once_across_replicas,
    cluster_admission,
    existing_policy_is_binding
);

async fn existing_policy_is_binding(db: Db) {
    let release = Release::new();
    let gateway = release.shell(db.store.clone(), Reach::Node);
    let mut claims = release.claims();
    let now = 1_797_667_200_000;
    claims.iat = now / 1000;
    claims.exp = claims.iat + 60;
    run(&gateway, Event::Timer, now).await;
    let mut document = running::document(1, 8080, "active");
    document["workspace"] = serde_json::json!(claims.stage.workspace);
    document["apps"][0]["checkPaths"] = serde_json::json!(["/health.json"]);
    let (offer, mut parts) = running::ControlPlane::offer_with(&release.signer, &document);
    let took = gateway
        .event(Event::Policy(offer), now, &mut parts)
        .await
        .expect("policy");
    assert!(matches!(took, Decision::PolicyTaken { .. }));
    for change in [
        (|c: &mut Claims| c.path = "/check".into()) as fn(&mut Claims),
        |c| c.stage.host = "new.example.com".into(),
        |c| c.stage.to = Upstream::Port(8081),
        |c| {
            c.stage.app = "app_other".into();
            c.aud = c.stage.audience();
        },
    ] {
        let mut bad = claims.clone();
        change(&mut bad);
        let order = release.order(&bad, &release.signer);
        assert!(matches!(
            run(&gateway, order, now).await,
            Decision::End {
                code: "test_path_refused"
            }
        ));
    }
    let order = release.order(&claims, &release.signer);
    assert!(matches!(
        run(&gateway, order, now).await,
        Decision::Forward(_)
    ));
    db.done().await;
}

async fn run(shell: &Shell, event: Event, now: u64) -> Decision {
    shell
        .event(event, now, &mut Nothing)
        .await
        .expect("core decision")
}

async fn signed_once_across_replicas(db: Db) {
    let release = Release::new();
    let first = release.shell(db.store.clone(), Reach::Node);
    let reopened = db.again().await;
    let second = release.shell(reopened.clone(), Reach::Node);
    let claims = release.claims();
    let now = claims.iat * 1000;
    run(&first, Event::Timer, now).await;
    run(&second, Event::Timer, now).await;
    let order = || release.order(&claims, &release.signer);
    let refused = |d: &Decision| {
        matches!(
            d,
            Decision::End {
                code: "test_path_refused"
            }
        )
    };
    assert!(refused(
        &run(&first, release.order(&claims, &key()), now).await
    ));
    assert!(refused(&run(&first, order(), now - 1).await));
    assert!(refused(&run(&first, order(), now + 60_000).await));
    for change in [
        (|c: &mut Claims| c.stage.gateway.push('x')) as fn(&mut Claims),
        |c| c.stage.workspace.push('x'),
        |c| c.stage.program = format!("sha256:{}", "b".repeat(64)),
        |c| c.stage.owner.push('x'),
        |c| c.stage.host = "apps.example.com".into(),
        |c| c.stage.app.push('x'),
        |c| c.stage.environment.push('x'),
        |c| c.method = "POST".into(),
        |c| c.exp += 1,
        |c| c.path = "/not-approved".into(),
        |c| c.stage.closed.push(c.path.clone()),
        |c| {
            c.path = "/.ever/hello".into();
            c.stage.checks = vec![c.path.clone()];
        },
    ] {
        let mut bad = claims.clone();
        change(&mut bad);
        assert!(refused(
            &run(&first, release.order(&bad, &release.signer), now).await
        ));
    }
    assert_eq!(db.count("gtw_once").await, 0);
    let (a, b) = tokio::join!(run(&first, order(), now), run(&second, order(), now));
    assert_eq!(usize::from(refused(&a)) + usize::from(refused(&b)), 1);
    assert!(matches!(a, Decision::Forward(_)) || matches!(b, Decision::Forward(_)));
    assert!(refused(&run(&second, order(), now + 1).await));
    assert_eq!(db.count("gtw_once").await, 1);
    assert!(db.count("gtw_audit").await >= 18);
    reopened.close().await;
    db.done().await;
}

async fn cluster_admission(db: Db) {
    let release = Release::new();
    let gateway = release.shell(db.store.clone(), Reach::Cluster);
    let mut claims = release.claims();
    let now = claims.iat * 1000;
    run(&gateway, Event::Timer, now).await;
    let address = format!(
        "http://app-{}-web.eo-private-{}:8080",
        "b".repeat(32),
        "a".repeat(32)
    );
    for to in [
        Upstream::Port(8080),
        Upstream::Service("http://127.0.0.1:8080".into()),
        Upstream::Service("http://kubernetes.default:443".into()),
        Upstream::Service(format!("{address}/extra")),
        Upstream::Service(format!("{address}@127.0.0.1:80")),
    ] {
        claims.stage.to = to;
        let decision = run(&gateway, release.order(&claims, &release.signer), now).await;
        assert!(matches!(decision, Decision::End { .. }));
    }
    claims.stage.to = Upstream::Service(address.clone());
    let decision = run(&gateway, release.order(&claims, &release.signer), now).await;
    let Decision::Forward(request) = decision else {
        panic!("approved Service was refused");
    };
    assert_eq!(request.to, Upstream::Service(address));
    assert_eq!(request.path, "/health.json");
    db.done().await;
}

#[tokio::test]
async fn control_requires_the_approved_release_and_exact_private_path() {
    let hub = ProbeHub::default();
    let mut release = Release::new();
    assert!(hub.bind(release.approval(), key()).is_err());
    let bound = hub
        .bind(release.approval(), release.signer.clone())
        .expect("bound");
    for path in [
        "/other",
        "/health.json?token=redacted",
        "/internal",
        "/%2e%2e/health.json",
    ] {
        let probe = ProbeCall {
            path: path.into(),
            ..release.call()
        };
        assert!(bound.call(&probe).await.is_err());
    }
    let mut probe = release.call();
    probe.version.push('x');
    assert!(bound.call(&probe).await.is_err());
    probe = release.call();
    probe.app.environment.push('x');
    assert!(bound.call(&probe).await.is_err());
    release.route.access.default = ever_one_app_gateway_api::DefaultAccess::Public;
    assert!(
        hub.bind(release.approval(), release.signer.clone())
            .is_err()
    );
    release.route.access = Access::default();
    release.route.upstream = AppUpstream::Service("http://untrusted.example.com:8080".into());
    assert!(
        hub.bind(release.approval(), release.signer.clone())
            .is_err()
    );
}
