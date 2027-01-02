//! The fakes behave as the Runtime API, the inference gateway and bao-edge do (spec 016).

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::too_many_lines,
    reason = "tests: one scenario per test, asserted step by step"
)]

use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use ever_one_instance_fakes::{Canned, Fakes, FakesOptions, SignatureMode, TokenSpec};
use ever_one_instance_proto::enroll::{EnrollRequest, EnrollResponse, HostFacts};
use ever_one_instance_proto::link::{Ack, Body, FRAME_VERSION, Frame, Hello, Ping, TaskCancel};
use ever_one_instance_proto::routes::{
    CertRenewRequest, InstanceState, METER_SCHEMA, MeterAck, MeterBatch, MeterEvent, MeterKind,
    MeterReason, RuntimeKind, SecretsLeaseRequest, UploadGrant, UploadRequest,
};
use ever_one_instance_proto::{SIGNATURE_HEADER, canonical_json, paths};
use futures_util::{SinkExt as _, StreamExt as _};
use rcgen::string::Ia5String;
use rcgen::{CertificateParams, DistinguishedName, DnType, KeyPair, SanType};
use time::OffsetDateTime;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;

fn csr(instance_id: &str) -> (KeyPair, String) {
    let key = KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
    let mut params = CertificateParams::default();
    let mut dn = DistinguishedName::new();
    dn.push(DnType::CommonName, format!("ins_{instance_id}"));
    params.distinguished_name = dn;
    params.subject_alt_names = vec![SanType::URI(
        Ia5String::try_from(format!("spiffe://one.ever.co/instance/{instance_id}")).unwrap(),
    )];
    let pem = params.serialize_request(&key).unwrap().pem().unwrap();
    (key, pem)
}

fn http(fakes: &Fakes, identity: Option<(&str, &str)>) -> reqwest::Client {
    reqwest::Client::builder()
        .use_preconfigured_tls(fakes.ca.client_config(identity).unwrap())
        .build()
        .unwrap()
}

fn enroll_request(instance_id: &str, token: &str, csr: &str) -> EnrollRequest {
    EnrollRequest {
        instance_id: instance_id.into(),
        machine_id: "mch_1".into(),
        token: token.into(),
        csr: csr.into(),
        image_version: "ever-agent-base-2026.10.1".into(),
        selftest: serde_json::Value::Null,
        host_facts: HostFacts {
            provider_server_id: "srv".into(),
            boot_id: "boot".into(),
            backend: "hetzner".into(),
            isolation: "vm".into(),
            arch: "x86_64".into(),
            vcpu: 4,
            mem_mb: 8192,
            disk_gb: 80,
            ts_hostname: "ag-x".into(),
            agent_version: "0.1.0".into(),
            instance_proto_version: "1.1.0".into(),
        },
    }
}

fn verify(public_b64: &str, message: &[u8], signature_b64: &str) -> bool {
    let public = base64::engine::general_purpose::STANDARD
        .decode(public_b64.trim())
        .unwrap();
    let signature = base64::engine::general_purpose::STANDARD
        .decode(signature_b64.trim())
        .unwrap();
    ring::signature::UnparsedPublicKey::new(&ring::signature::ED25519, public)
        .verify(message, &signature)
        .is_ok()
}

async fn refusal(response: reqwest::Response) -> (u16, String) {
    let status = response.status().as_u16();
    let body: serde_json::Value = response.json().await.unwrap();
    (
        status,
        body["reason"].as_str().unwrap_or_default().to_owned(),
    )
}

#[tokio::test]
async fn enrollment_signs_its_response_and_refuses_with_the_one_error_shape() {
    let fakes = Fakes::start(FakesOptions::default()).await.unwrap();
    let anonymous = http(&fakes, None);
    let url = format!("{}{}", fakes.controller.url(), paths::ENROLL);
    let token = fakes.controller.issue_token(TokenSpec {
        instance_id: "i-1".into(),
        machine_id: Some("mch_1".into()),
        image_version: Some("ever-agent-base-2026.10.1".into()),
    });
    assert!(ever_one_instance_proto::enroll::plausible_token(&token));
    let (_key, csr_pem) = csr("i-1");

    let mut wrong_machine = enroll_request("i-1", &token, &csr_pem);
    wrong_machine.machine_id = "mch_2".into();
    let r = anonymous
        .post(&url)
        .json(&wrong_machine)
        .send()
        .await
        .unwrap();
    assert_eq!(refusal(r).await, (401, "binding_mismatch".into()));
    let mut wrong_image = enroll_request("i-1", &token, &csr_pem);
    wrong_image.image_version = "ever-agent-base-2026.09".into();
    let r = anonymous
        .post(&url)
        .json(&wrong_image)
        .send()
        .await
        .unwrap();
    assert_eq!(refusal(r).await, (401, "image_mismatch".into()));

    let r = anonymous
        .post(&url)
        .json(&enroll_request("i-1", &token, &csr_pem))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let signature = r
        .headers()
        .get(SIGNATURE_HEADER)
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();
    let raw: serde_json::Value = r.json().await.unwrap();
    assert!(verify(
        &fakes.controller.enroll_public_key_pem(),
        canonical_json(&raw).as_bytes(),
        &signature
    ));
    let response: EnrollResponse = serde_json::from_value(raw).unwrap();
    assert_eq!(response.ca_chain, fakes.ca.ca_pem());
    assert_eq!(response.bao_role, "instance-i-1");
    assert_eq!(response.tailnet_endpoints.llm_url, fakes.gateway.url());
    assert_eq!(response.tailnet_endpoints.bao_url, fakes.bao.url());
    assert_eq!(
        response.tailnet_endpoints.link_url,
        fakes.controller.link_url()
    );
    let der = rustls::pki_types::CertificateDer::from(
        x509_parser::pem::parse_x509_pem(response.client_cert.as_bytes())
            .unwrap()
            .1
            .contents,
    );
    assert_eq!(
        ever_one_instance_fakes::instance_id_of(der.as_ref()).as_deref(),
        Some("i-1")
    );

    let r = anonymous
        .post(&url)
        .json(&enroll_request("i-1", &token, &csr_pem))
        .send()
        .await
        .unwrap();
    assert_eq!(
        refusal(r).await,
        (401, "token_invalid".into()),
        "single use"
    );

    fakes.controller.set_signature_mode(SignatureMode::Bad);
    let token = fakes.controller.issue_token(TokenSpec {
        instance_id: "i-1".into(),
        machine_id: None,
        image_version: None,
    });
    let r = anonymous
        .post(&url)
        .json(&enroll_request("i-1", &token, &csr_pem))
        .send()
        .await
        .unwrap();
    let signature = r
        .headers()
        .get(SIGNATURE_HEADER)
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();
    let raw: serde_json::Value = r.json().await.unwrap();
    assert!(!verify(
        &fakes.controller.enroll_public_key_pem(),
        canonical_json(&raw).as_bytes(),
        &signature
    ));
    fakes.controller.set_signature_mode(SignatureMode::Missing);
    let token = fakes.controller.issue_token(TokenSpec {
        instance_id: "i-1".into(),
        machine_id: None,
        image_version: None,
    });
    let r = anonymous
        .post(&url)
        .json(&enroll_request("i-1", &token, &csr_pem))
        .send()
        .await
        .unwrap();
    assert!(r.headers().get(SIGNATURE_HEADER).is_none());
    assert_eq!(fakes.controller.enroll_requests().len(), 6);
}

fn event(instance: &str, boot: &str, seq: u64) -> MeterEvent {
    MeterEvent {
        schema: METER_SCHEMA.into(),
        event_id: ulid::Ulid::new().to_string(),
        instance_id: instance.into(),
        boot_id: boot.into(),
        seq,
        kind: MeterKind::StateChange,
        state: InstanceState::Ready,
        prev_state: Some(InstanceState::Ready),
        reason: Some(MeterReason::Recovery),
        task_id: None,
        occurred_at: OffsetDateTime::now_utc(),
        mono_ms: seq,
        release: "r@1".into(),
        runtime: RuntimeKind::ClaudeCode,
    }
}

#[tokio::test]
async fn meter_events_are_deduplicated_acked_and_rejected() {
    let fakes = Fakes::start(FakesOptions::default()).await.unwrap();
    let (cert, key) = fakes
        .ca
        .issue_instance("i-1", Duration::from_secs(3600))
        .unwrap();
    let client = http(&fakes, Some((&cert, &key)));
    let url = format!("{}{}", fakes.controller.url(), paths::METER_EVENTS);
    let (e1, e2) = (event("i-1", "b1", 1), event("i-1", "b1", 2));
    let mut bad = event("i-1", "b1", 3);
    bad.seq = 0;
    let rejected = event("i-1", "b2", 1);
    fakes
        .controller
        .reject_event_ids([rejected.event_id.clone()]);
    let batch = MeterBatch {
        events: vec![e1.clone(), e2.clone(), e1.clone(), bad, rejected],
    };
    let ack: MeterAck = client
        .post(&url)
        .json(&batch)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(ack.acked.get("b1"), Some(&2));
    assert!(!ack.acked.contains_key("b2"));
    assert_eq!(ack.rejected.len(), 2);
    assert_eq!(fakes.controller.meter_events().len(), 2);
    fakes.controller.meter_429(1);
    let r = client
        .post(&url)
        .json(&MeterBatch { events: vec![e2] })
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 429);
    assert_eq!(fakes.controller.meter_posts(), 2);
    let r = http(&fakes, None)
        .post(&url)
        .json(&MeterBatch::default())
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 401, "a client certificate is required");
}

fn up(body: Body, seq: Option<u64>) -> Message {
    Message::Text(
        serde_json::to_string(&Frame {
            v: FRAME_VERSION,
            id: ulid::Ulid::new().to_string(),
            seq,
            ts: OffsetDateTime::now_utc(),
            body,
        })
        .unwrap()
        .into(),
    )
}

type Ws =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

async fn connect(fakes: &Fakes, cert: &str, key: &str) -> Ws {
    let mut request = fakes.controller.link_url().into_client_request().unwrap();
    request.headers_mut().insert(
        "Sec-WebSocket-Protocol",
        ever_one_instance_proto::link::SUBPROTOCOL.parse().unwrap(),
    );
    let config = fakes.ca.client_config(Some((cert, key))).unwrap();
    let (ws, response) = tokio_tungstenite::connect_async_tls_with_config(
        request,
        None,
        false,
        Some(tokio_tungstenite::Connector::Rustls(Arc::new(config))),
    )
    .await
    .unwrap();
    assert_eq!(
        response.headers().get("sec-websocket-protocol").unwrap(),
        ever_one_instance_proto::link::SUBPROTOCOL
    );
    ws
}

async fn next(ws: &mut Ws) -> Frame {
    loop {
        if let Message::Text(text) = tokio::time::timeout(Duration::from_mins(1), ws.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap()
        {
            return serde_json::from_str(text.as_str()).unwrap();
        }
    }
}

fn hello(state: InstanceState) -> Body {
    Body::Hello(Hello {
        instance_id: "i-1".into(),
        boot_id: "b1".into(),
        agent_version: "0.1.0".into(),
        instance_proto_version: "1.1.0".into(),
        release: None,
        state,
        outbox_head_seq: 0,
        last_down_id: None,
        t0: OffsetDateTime::now_utc(),
    })
}

#[tokio::test]
async fn the_link_acks_durable_frames_once_and_redelivers_unacked_down_frames() {
    let fakes = Fakes::start(FakesOptions::default()).await.unwrap();
    let (cert, key) = fakes
        .ca
        .issue_instance("i-1", Duration::from_secs(3600))
        .unwrap();
    let mut ws = connect(&fakes, &cert, &key).await;
    ws.send(up(hello(InstanceState::Ready), None))
        .await
        .unwrap();
    let Body::Welcome(welcome) = next(&mut ws).await.body else {
        panic!("no welcome");
    };
    assert_eq!(welcome.ack_up_to_seq, 0);
    assert_eq!(
        welcome.instance_proto_version,
        ever_one_instance_proto::PROTO_VERSION
    );
    let alert = || {
        Body::Alert(ever_one_instance_proto::link::Alert {
            code: "clock.skew".into(),
            severity: "warning".into(),
            task_id: None,
            detail: serde_json::Value::Null,
        })
    };
    ws.send(up(alert(), Some(1))).await.unwrap();
    let Body::Uack(uack) = next(&mut ws).await.body else {
        panic!("no uack");
    };
    assert_eq!(uack.up_to_seq, 1);
    ws.send(up(alert(), Some(1))).await.unwrap();
    let _ = next(&mut ws).await;
    assert_eq!(fakes.controller.duplicates(), 1);
    ws.send(up(
        Body::Ping(Ping {
            t0: OffsetDateTime::now_utc(),
        }),
        None,
    ))
    .await
    .unwrap();
    assert!(matches!(next(&mut ws).await.body, Body::Pong(_)));

    let id = fakes.controller.send_down(Body::TaskCancel(TaskCancel {
        task_id: "t1".into(),
        reason: "client".into(),
    }));
    let down = next(&mut ws).await;
    assert_eq!(down.id, id);
    fakes.controller.disconnect();
    while let Some(Ok(message)) = ws.next().await {
        if message.is_close() {
            break;
        }
    }
    assert!(!fakes.controller.connected());

    let mut ws = connect(&fakes, &cert, &key).await;
    ws.send(up(hello(InstanceState::Ready), None))
        .await
        .unwrap();
    let Body::Welcome(welcome) = next(&mut ws).await.body else {
        panic!("no welcome");
    };
    assert_eq!(welcome.ack_up_to_seq, 1, "the persisted head");
    let again = next(&mut ws).await;
    assert_eq!(again.id, id, "unacked down frames are redelivered");
    ws.send(up(
        Body::Ack(Ack {
            ids: vec![id.clone()],
        }),
        None,
    ))
    .await
    .unwrap();
    for _ in 0..3_000 {
        if fakes.controller.acked_down() == vec![id.clone()] {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(fakes.controller.acked_down(), vec![id]);
    assert_eq!(fakes.controller.connections(), 2);
    assert_eq!(fakes.controller.hellos().len(), 2);
    assert_eq!(fakes.controller.durable_bodies().len(), 1);
}

#[tokio::test]
async fn bao_edge_logs_in_reads_renews_and_refuses_after_revocation() {
    let fakes = Fakes::start(FakesOptions::default()).await.unwrap();
    let (cert, key) = fakes
        .ca
        .issue_instance("i-1", Duration::from_secs(3600))
        .unwrap();
    let client = http(&fakes, Some((&cert, &key)));
    let base = fakes.bao.url();
    let login = |name: &'static str| {
        client
            .post(format!("{base}/v1/auth/cert/login"))
            .json(&serde_json::json!({ "name": name }))
            .send()
    };
    assert_eq!(login("instance-i-2").await.unwrap().status(), 403);
    let auth: serde_json::Value = login("instance-i-1").await.unwrap().json().await.unwrap();
    let token = auth["auth"]["client_token"].as_str().unwrap().to_owned();
    assert_eq!(auth["auth"]["lease_duration"], 3600);
    let read = |id: &str, item: &str, token: &str| {
        client
            .get(format!("{base}/v1/kv-instances/data/{id}/{item}"))
            .header("X-Vault-Token", token)
            .send()
    };
    let llm: serde_json::Value = read("i-1", "llm", &token)
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(llm["data"]["data"]["token"], fakes.bao.llm_token());
    assert!(fakes.bao.llm_token().starts_with("etlp_"));
    assert_eq!(read("i-2", "llm", &token).await.unwrap().status(), 403);
    let renewed = client
        .post(format!("{base}/v1/auth/token/renew-self"))
        .header("X-Vault-Token", &token)
        .send()
        .await
        .unwrap();
    assert_eq!(renewed.status(), 200);
    fakes.bao.revoke_all();
    assert_eq!(read("i-1", "llm", &token).await.unwrap().status(), 403);
    let auth: serde_json::Value = login("instance-i-1").await.unwrap().json().await.unwrap();
    let token = auth["auth"]["client_token"].as_str().unwrap().to_owned();
    assert_eq!(read("i-1", "relay", &token).await.unwrap().status(), 200);
    let revoked = client
        .post(format!("{base}/v1/auth/token/revoke-self"))
        .header("X-Vault-Token", &token)
        .send()
        .await
        .unwrap();
    assert_eq!(revoked.status(), 204);
    assert_eq!(read("i-1", "relay", &token).await.unwrap().status(), 403);
    assert_eq!(
        (
            fakes.bao.logins(),
            fakes.bao.renewals(),
            fakes.bao.revocations()
        ),
        (2, 1, 1)
    );
    assert_eq!(fakes.bao.reads(), ["llm", "relay"]);
    // Without a client certificate the handshake itself fails.
    assert!(
        http(&fakes, None)
            .post(format!("{base}/v1/auth/cert/login"))
            .send()
            .await
            .is_err()
    );
}

#[tokio::test]
async fn the_gateway_replays_recordings_with_costs_and_budget_refusals() {
    let fakes = Fakes::start(FakesOptions::default()).await.unwrap();
    let (cert, key) = fakes
        .ca
        .issue_instance("i-1", Duration::from_secs(3600))
        .unwrap();
    let client = http(&fakes, Some((&cert, &key)));
    let url = format!("{}/v1/messages", fakes.gateway.url());
    let body = serde_json::json!({ "model": "anthropic/claude-sonnet-5-5", "stream": true, "messages": [] });
    let r = client.post(&url).json(&body).send().await.unwrap();
    assert_eq!(r.status(), 401, "no bearer");
    let r = client
        .post(&url)
        .bearer_auth(fakes.bao.llm_token())
        .header("X-Ever-Run", "run-1")
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    assert_eq!(r.headers().get("x-ever-cost-micros").unwrap(), "1500");
    assert_eq!(
        r.headers().get("content-type").unwrap(),
        "text/event-stream"
    );
    let text = r.text().await.unwrap();
    assert!(text.contains("message_start") && text.contains("anthropic/claude-sonnet-5-5"));
    assert!(text.contains("\"output_tokens\":42"));
    let chat = client
        .post(format!("{}/v1/chat/completions", fakes.gateway.url()))
        .bearer_auth(fakes.bao.llm_token())
        .json(&serde_json::json!({ "model": "openai/gpt-5", "stream": true }))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    // The stream closes with the gateway's cost comment after `[DONE]` (spec 017 decision 25).
    assert!(
        chat.contains("\"usage\"")
            && chat.contains("data: [DONE]\n\n")
            && chat.ends_with(": x-ever-cost-micros=1500\n\n"),
        "{chat}"
    );
    let responses = client
        .post(format!("{}/v1/responses", fakes.gateway.url()))
        .bearer_auth(fakes.bao.llm_token())
        .json(&serde_json::json!({ "model": "openai/gpt-5-codex", "stream": true }))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(responses.contains("response.completed"));
    fakes.gateway.push_response(Canned {
        cost_micros: Some(7),
        ..Canned::json(200, &serde_json::json!({ "ok": true }))
    });
    let r = client
        .post(&url)
        .bearer_auth(fakes.bao.llm_token())
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(r.headers().get("x-ever-cost-micros").unwrap(), "7");
    fakes.gateway.set_budget_exhausted(true);
    let r = client
        .post(&url)
        .bearer_auth(fakes.bao.llm_token())
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 429);
    assert_eq!(
        r.json::<serde_json::Value>().await.unwrap()["error"],
        "budget_exhausted"
    );
    let requests = fakes.gateway.requests();
    assert_eq!(
        requests.len(),
        5,
        "the unauthenticated call is not recorded"
    );
    assert_eq!(requests[0].headers.get("x-ever-run").unwrap(), "run-1");
    assert_eq!(requests[0].body["model"], "anthropic/claude-sonnet-5-5");
}

#[tokio::test]
async fn bundles_uploads_leases_tokens_and_renewal() {
    let mut opts = FakesOptions::default();
    opts.controller.lease_items.insert(
        "mcp/linear".into(),
        [("LINEAR_API_KEY".to_owned(), "lin_fake".to_owned())].into(),
    );
    let fakes = Fakes::start(opts).await.unwrap();
    let pin = fakes
        .controller
        .publish_bundle(&[("agent.toml", b"schema_version = 1\n")], "juno", "1.0.0")
        .unwrap();
    let bytes = http(&fakes, None)
        .get(&pin.bundle_url)
        .send()
        .await
        .unwrap()
        .bytes()
        .await
        .unwrap();
    assert_eq!(ever_one_instance_fakes::sha256_hex(&bytes), pin.sha256);
    assert!(verify(
        &fakes.controller.release_public_key_pem(),
        pin.sha256.as_bytes(),
        &pin.signature
    ));

    let (cert, key) = fakes
        .ca
        .issue_instance("i-1", Duration::from_secs(3600))
        .unwrap();
    let client = http(&fakes, Some((&cert, &key)));
    let api = fakes.controller.url();
    let grant: UploadGrant = client
        .post(format!("{api}{}", paths::UPLOADS))
        .json(&UploadRequest {
            kind: "recording".into(),
            content_type: "application/x-asciicast".into(),
            bytes: 3,
            sha256: ever_one_instance_fakes::sha256_hex(b"abc"),
            task_id: None,
        })
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let put = http(&fakes, None)
        .put(&grant.url)
        .body("abc")
        .send()
        .await
        .unwrap();
    assert_eq!(put.status(), 200);
    assert_eq!(fakes.controller.uploads()[0].1, b"abc");

    let lease = |item: &str| {
        client
            .post(format!("{api}{}", paths::SECRETS_LEASE))
            .json(&SecretsLeaseRequest { item: item.into() })
            .send()
    };
    let ok: serde_json::Value = lease("mcp/linear").await.unwrap().json().await.unwrap();
    assert_eq!(ok["values"]["LINEAR_API_KEY"], "lin_fake");
    let refused = lease("mcp/slack").await.unwrap();
    assert_eq!(refused.status(), 403);
    assert_eq!(
        refused.json::<serde_json::Value>().await.unwrap()["error"],
        "item_not_allowed"
    );

    let token: serde_json::Value = client
        .post(format!("{api}{}", paths::GITHUB_TOKEN))
        .json(&serde_json::json!({ "repo": "acme/web", "purpose": "git" }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(token["token"].as_str().unwrap().starts_with("ghs_fake"));

    let (_k, csr_pem) = csr("i-1");
    let renew = |nonce: Option<String>, csr_pem: String| {
        client
            .post(format!("{api}{}", paths::CERT_RENEW))
            .json(&CertRenewRequest {
                csr: csr_pem,
                current_serial: "00".into(),
                rotate_nonce: nonce,
            })
            .send()
    };
    assert_eq!(renew(None, csr_pem.clone()).await.unwrap().status(), 200);
    assert_eq!(
        renew(Some("forged".into()), csr_pem.clone())
            .await
            .unwrap()
            .status(),
        403
    );
    let nonce = fakes.controller.issue_rotate_nonce();
    assert_eq!(
        renew(Some(nonce.clone()), csr_pem.clone())
            .await
            .unwrap()
            .status(),
        200
    );
    assert_eq!(
        renew(Some(nonce), csr_pem).await.unwrap().status(),
        403,
        "single use"
    );
    let (_k, other) = csr("i-2");
    assert_eq!(renew(None, other).await.unwrap().status(), 403);
    assert_eq!(fakes.controller.renewals(), 2);

    fakes.controller.revoke_instance("i-1");
    let r = lease("mcp/linear").await.unwrap();
    assert_eq!(r.status(), 401, "a revoked identity is refused");
}

#[tokio::test]
async fn config_updates_are_signed_over_the_payload_without_the_signature() {
    let fakes = Fakes::start(FakesOptions::default()).await.unwrap();
    let update = ever_one_instance_proto::link::ConfigUpdate {
        config_version: 2,
        egress_allow: serde_json::Value::Null,
        budget_overrides: serde_json::Value::Null,
        allowed_models: None,
        toolchains: serde_json::Value::Null,
        managed: false,
        gate_mode: "no_gate".into(),
        gate: ever_one_instance_proto::enroll::GateSettings::default(),
        retention_days: 30,
        runtime_flags: ever_one_instance_proto::link::RuntimeFlags {
            openclaw_allowed: true,
            attach_override: false,
        },
        signature: None,
    };
    let signed = fakes.controller.signed_config_update(update);
    let mut value = serde_json::to_value(&signed).unwrap();
    let signature = value.as_object_mut().unwrap().remove("signature").unwrap();
    assert!(verify(
        &fakes.controller.enroll_public_key_pem(),
        canonical_json(&value).as_bytes(),
        signature.as_str().unwrap()
    ));
}
