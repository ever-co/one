//! Spec 027 / H06 decision 17 (A-H06-10 on One's side): a node without public ingress serves its
//! route through One's relay. The relay listens for plain HTTP and for TLS; a client names the
//! node's generated host (its `Host`, or its handshake's SNI), the relay asks the node to dial back
//! (`edge.tunnel`), and the agent's own tunnel connects its edge's port (here a stand-in on this
//! machine) to the relay's WebSocket. The bytes go both ways untouched, the handshake included, and
//! each stream is counted in `p_target_node.relay_usage`. A host no tunnelled node serves gets a
//! 404 from the relay, and nothing reaches the node.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use axum::http::{Method, StatusCode};
use ever_one_deploy_api::workload::Workload;
use ever_one_deploy_api::workload_target::{
    IdempotencyKey, Subject, TargetCx, TargetDirectory, TargetKind, WorkloadTargets,
};
use ever_one_edge_api::tunnel::{RelayListeners, TunnelPort};
use ever_one_node_proto::{Command, Outcome};
use ever_one_runner_agent::edge::tunnel::{EdgePorts, EdgeTunnel};
use ever_one_runner_agent::engine::FakeEngine;
use ever_one_runner_agent::link::{CommandHandler, Handlers, Transport};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

use super::{agent_with, base, link_mode, served_app, server, tag, unique};

/// The node's edge: takes every scope and keeps what it was sent.
#[derive(Default)]
struct Recorded(Mutex<Vec<Value>>);

#[async_trait]
impl CommandHandler for Recorded {
    async fn handle(&self, command: &Command) -> Outcome {
        self.0.lock().unwrap().push(command.payload.clone());
        Outcome::Ok {
            value: json!({ "applied": true }),
        }
    }
}

/// The node's edge ports: stand-ins on this machine.
struct StandIn {
    http: u16,
    https: u16,
}

#[async_trait]
impl EdgePorts for StandIn {
    async fn port(&self, which: TunnelPort) -> u16 {
        match which {
            TunnelPort::Http => self.http,
            TunnelPort::Https => self.https,
        }
    }
}

/// The edge's HTTP port: answers each request with its `Host` and path.
async fn http_edge() -> u16 {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut head = Vec::new();
                let mut buf = [0_u8; 1024];
                while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                    match stream.read(&mut buf).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => head.extend_from_slice(&buf[..n]),
                    }
                }
                let text = String::from_utf8_lossy(&head).into_owned();
                let path = text.split(' ').nth(1).unwrap_or("/").to_owned();
                let body = format!("served by the node through the relay: {path}\n");
                let answer = format!(
                    "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(answer.as_bytes()).await;
                let _ = stream.shutdown().await;
            });
        }
    });
    port
}

/// The edge's HTTPS port: says how many bytes the client's first flight had and what it began
/// with (the relay passes the handshake through untouched).
async fn tls_edge() -> u16 {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut got = Vec::new();
                let _ = stream.read_to_end(&mut got).await;
                let answer = format!("handshake: {} bytes, first {:#04x}\n", got.len(), got[0]);
                let _ = stream.write_all(answer.as_bytes()).await;
                let _ = stream.shutdown().await;
            });
        }
    });
    port
}

/// A TLS record holding a `ClientHello` that names `host` (SNI).
fn client_hello(host: &str) -> Vec<u8> {
    let name = host.as_bytes();
    let name_len = u16::try_from(name.len()).unwrap();
    let mut sni = (name_len + 3).to_be_bytes().to_vec();
    sni.push(0);
    sni.extend_from_slice(&name_len.to_be_bytes());
    sni.extend_from_slice(name);
    let mut extensions = vec![0, 0];
    extensions.extend_from_slice(&u16::try_from(sni.len()).unwrap().to_be_bytes());
    extensions.extend_from_slice(&sni);
    let mut body = vec![3, 3];
    body.extend_from_slice(&[7; 32]);
    body.extend_from_slice(&[0, 0, 2, 0x13, 0x01, 1, 0]);
    body.extend_from_slice(&u16::try_from(extensions.len()).unwrap().to_be_bytes());
    body.extend_from_slice(&extensions);
    let len = u32::try_from(body.len()).unwrap().to_be_bytes();
    let mut handshake = vec![1, len[1], len[2], len[3]];
    handshake.extend_from_slice(&body);
    let mut record = vec![0x16, 3, 1];
    record.extend_from_slice(&u16::try_from(handshake.len()).unwrap().to_be_bytes());
    record.extend_from_slice(&handshake);
    record
}

/// What the relay at `address` answered `bytes` (the client then finishes writing).
async fn through(address: &str, bytes: &[u8]) -> String {
    let exchange = async {
        let mut client = tokio::net::TcpStream::connect(address).await.unwrap();
        client.write_all(bytes).await.unwrap();
        client.shutdown().await.unwrap();
        let mut answer = Vec::new();
        let _ = client.read_to_end(&mut answer).await;
        String::from_utf8_lossy(&answer).into_owned()
    };
    tokio::time::timeout(crate::e2e::GIVE_UP, exchange)
        .await
        .expect("the relay answered in time")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_node_without_public_ingress_serves_its_route_through_the_relay() {
    let scratch = std::env::temp_dir().join(format!("one-relay-{}", ulid::Ulid::new()));
    // Port 0: the relay binds whatever port the system gives it and says which. A port picked
    // free here and bound later could be taken in between by another test (CI: "Address
    // already in use").
    let relay = json!({ "target-node": { "relay": {
        "http_listen": "127.0.0.1:0", "https_listen": "127.0.0.1:0",
    } } });
    let Some(app) = served_app(&scratch, relay).await else {
        return;
    };
    let listeners = app
        .assembled
        .composition
        .host
        .resources()
        .get::<RelayListeners>()
        .unwrap();
    let bound = |port| {
        listeners
            .address(port)
            .unwrap_or_else(|| panic!("the relay's {port:?} listener is bound"))
            .to_string()
    };
    let (plain_relay, tls_relay) = (bound(TunnelPort::Http), bound(TunnelPort::Https));
    assert_ne!(plain_relay, tls_relay, "two listeners");
    let pool = app.inspect();
    let mut owner = app.sign_in(&unique("relay")).await;
    let (server_id, token) = server(&app, &mut owner).await;
    let edge = Arc::new(Recorded::default());
    let ports = Arc::new(StandIn {
        http: http_edge().await,
        https: tls_edge().await,
    });
    let _node = agent_with(
        &base(&app),
        &token,
        Transport::WebSocket,
        &scratch,
        Handlers::new()
            .with(ever_one_node_proto::command::EDGE_APPLY, edge.clone())
            .with(
                ever_one_node_proto::command::EDGE_TUNNEL,
                Arc::new(EdgeTunnel::new(&base(&app), ports)),
            ),
        Some(Arc::new(FakeEngine::new())),
    );
    link_mode(&mut owner, &server_id, "ws", 20).await;
    let target_id: String =
        sqlx::query_scalar("SELECT id FROM p_compute.targets WHERE server_id = $1")
            .bind(&server_id)
            .fetch_one(pool)
            .await
            .unwrap();
    // A home lab behind NAT: no public ingress, whatever the probe saw.
    sqlx::query(
        "UPDATE p_compute.targets SET config = config || '{\"ingress\": \"relay\"}'::jsonb
          WHERE id = $1",
    )
    .bind(&target_id)
    .execute(pool)
    .await
    .unwrap();

    let t = tag();
    let (status, project) = owner
        .call(
            Method::POST,
            "/v1/projects",
            Some(json!({ "name": format!("relay-{t}"), "kind": "app" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{project}");
    let (status, resource) = owner
        .call(
            Method::POST,
            "/v1/resources",
            Some(json!({
                "project": project["slug"], "environment": "production", "kind": "app",
                "name": "web",
                "spec": {
                    "image": "ghcr.io/acme/shop:1.4",
                    "processes": [{ "name": "web", "ports": [{ "name": "http", "port": 8080 }] }],
                    "routes": [{ "name": "web", "process": "web", "port": "http" }]
                },
                "placement": { "target": target_id },
            })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{resource}");

    let resources = app.assembled.composition.host.resources();
    let adapter = resources
        .get::<WorkloadTargets>()
        .unwrap()
        .require(TargetKind::Node)
        .unwrap();
    let target = resources
        .get::<TargetDirectory>()
        .unwrap()
        .resolve(&target_id)
        .await
        .unwrap()
        .unwrap();
    let subject = Subject::new(
        target.workspace.unwrap(),
        project["id"].as_str().unwrap(),
        resource["environment_id"].as_str().unwrap(),
        resource["id"].as_str().unwrap(),
    );
    let workload: Workload = serde_json::from_value(json!({
        "processes": [{
            "name": "web",
            "image": {
                "registry": "ghcr.io", "repository": "acme/shop",
                "digest": format!("sha256:{}", "a".repeat(64)),
            },
            "ports": [{ "name": "http", "port": 8080 }],
            "replicas": 1,
        }],
        "routes": [{ "name": "web", "process": "web", "port": "http" }],
    }))
    .unwrap();
    let cx = TargetCx::new();
    let key = IdempotencyKey::derived(&format!("e2e-relay-{t}"));
    let observed = adapter.observe(&cx, &target, &subject).await.unwrap();
    let plan = adapter
        .plan(&cx, &target, &workload, &observed)
        .await
        .unwrap();
    let mut applied = false;
    for _ in 0..crate::e2e::looks(200) {
        match adapter.apply(&cx, &target, &plan, key.clone()).await {
            Ok(_) => {
                applied = true;
                break;
            }
            Err(e) if e.may_pass() => tokio::time::sleep(Duration::from_millis(200)).await,
            Err(e) => panic!("the apply failed: {e}"),
        }
    }
    assert!(applied, "the apply never finished");
    let host = {
        let sent = edge.0.lock().unwrap();
        sent.last().unwrap()["state"]["http_routes"][0]["hosts"][0]
            .as_str()
            .unwrap()
            .to_owned()
    };

    // Plain HTTP by `Host`: the node's edge answers through the relay.
    let request = format!(
        "GET /hello HTTP/1.1\r\nHost: {}:80\r\nConnection: close\r\n\r\n",
        host.to_uppercase()
    );
    let answer = through(&plain_relay, request.as_bytes()).await;
    assert!(
        answer.starts_with("HTTP/1.1 200") && answer.contains("through the relay: /hello"),
        "{answer}"
    );
    // TLS by SNI: the handshake reaches the edge's HTTPS port as the client sent it.
    let hello = client_hello(&host);
    let answer = through(&tls_relay, &hello).await;
    assert_eq!(
        answer,
        format!("handshake: {} bytes, first 0x16\n", hello.len()),
        "the relay passes the handshake through untouched"
    );
    // A host no tunnelled node serves: the relay answers, and the node is not asked.
    let answer = through(
        &plain_relay,
        b"GET / HTTP/1.1\r\nHost: nobody.example.test\r\n\r\n",
    )
    .await;
    assert!(answer.starts_with("HTTP/1.1 404"), "{answer}");
    assert_eq!(
        through(&tls_relay, &client_hello("nobody.example.test")).await,
        ""
    );

    // Both streams are counted, both ways, on the node's day.
    let mut usage = (0_i64, 0_i64, 0_i64);
    for _ in 0..crate::e2e::looks(100) {
        usage = sqlx::query_as(
            "SELECT streams, bytes_up, bytes_down FROM p_target_node.relay_usage
              WHERE target_id = $1",
        )
        .bind(&target_id)
        .fetch_optional(pool)
        .await
        .unwrap()
        .unwrap_or_default();
        if usage.0 == 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(usage.0, 2, "two streams: {usage:?}");
    assert!(
        usage.1 > 0 && usage.2 >= i64::try_from(request.len() + hello.len()).unwrap(),
        "{usage:?}"
    );
}
