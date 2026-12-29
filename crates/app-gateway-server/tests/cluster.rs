//! Run both server replicas from the rendered pod arguments. The real store is a
//! unique PostgreSQL schema. Only the local control link and generated addresses
//! stand in for the cluster. Without a signed policy neither replica serves the app.
#![allow(
    clippy::expect_used,
    clippy::panic,
    reason = "assertions in an integration test"
)]

#[allow(
    unused_macros,
    clippy::print_stderr,
    reason = "this PostgreSQL-only test uses the shared database fixture and its opt-out report"
)]
mod common;

use std::collections::BTreeMap;
use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::{TcpListener, TcpStream};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use ever_one_k8s_render::app_gateway::Gateway;
use serde_json::{Value, json};

const LIMIT: Duration = Duration::from_secs(30);

fn gateway() -> Gateway {
    let image = json!({"registry":"registry.example.org","repository":"gateway","digest":format!("sha256:{}","1".repeat(64))});
    Gateway {
        id: "gtw_1".into(),
        workspace: "wks_1".into(),
        target: "tgt_1".into(),
        home: "apps.example.org".into(),
        owner: "cp_1".into(),
        policy_key: json!({"kty":"EC","crv":"P-256",
            "x":"f83OJ3D2xF1Bg8vub9tLe1gHMzV76e8Tus9uPHvRVEU","y":"x_FEzRu9m36HLN_tue659LNpXW6pCyStikYjKIWI5a0"}),
        image: serde_json::from_value(image.clone()).expect("gateway image"),
        bridge: serde_json::from_value(image).expect("bridge image"),
        control_host: "one.example.org".into(),
        secret: "app-store".into(),
        controller: "ingress".into(),
        controller_labels: BTreeMap::from([("app".into(), "edge".into())]),
        entry_ranges: vec!["127.0.0.1/32".into()],
        listener: "https".into(),
    }
}

fn start(args: &[String], store: &str) -> Child {
    let mut child = Command::new(env!("CARGO_BIN_EXE_ever-app-gateway"))
        .args(args)
        .env("EVER_APP_GATEWAY_STORE", store)
        .env("TOKIO_WORKER_THREADS", "2")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("start gateway");
    let keys = format!("k1 {}\n\n", URL_SAFE_NO_PAD.encode([7_u8; 32]));
    child
        .stdin
        .as_mut()
        .expect("parent pipe")
        .write_all(keys.as_bytes())
        .expect("keys");
    child
}

fn verify(child: &mut Child) -> Value {
    let out = child.stdout.take().expect("gateway ready output");
    let (send, recv) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut line = String::new();
        let _read = BufReader::new(out).read_line(&mut line);
        let _sent = send.send(line);
    });
    let line = recv.recv_timeout(LIMIT).expect("ready line in time");
    let ready: Value = serde_json::from_str(&line).expect("gateway emitted ready JSON");
    assert_eq!(ready["ready"], true);
    assert_eq!(ready["control"]["crv"], "P-256");
    let address = ready["front"]
        .as_str()
        .expect("front")
        .strip_prefix("port:")
        .expect("TCP");
    let mut stream = TcpStream::connect(address).expect("front listens");
    stream.set_read_timeout(Some(LIMIT)).expect("timeout");
    stream
        .write_all(b"GET /health HTTP/1.1\r\nHost: notes.example.org\r\nConnection: close\r\n\r\n")
        .expect("check");
    let mut answer = String::new();
    stream.read_to_string(&mut answer).expect("response");
    assert!(
        answer.starts_with("HTTP/1.1 4") || answer.starts_with("HTTP/1.1 5"),
        "{answer}"
    );
    ready["control"].clone()
}

fn drain(mut child: Child) {
    drop(child.stdin.take());
    let start = Instant::now();
    loop {
        if let Some(status) = child.try_wait().expect("status") {
            assert!(status.success());
            return;
        }
        assert!(start.elapsed() < LIMIT, "gateway did not drain");
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[tokio::test]
async fn rendered_cluster_replicas_share_control_identity_and_refuse_unknown_apps() {
    let Some(db) = common::Db::postgres().await else {
        return;
    };
    let common::At::Schema { address, schema } = &db.at else {
        panic!("expected a PostgreSQL schema")
    };
    let manifests = gateway().render().expect("restricted cluster plan");
    let pin = std::env::temp_dir().join(format!("gateway-pin-{}.json", common::fresh()));
    let manifest = |kind| {
        &manifests
            .resources
            .iter()
            .find(|r| r.info.kind == kind)
            .expect("manifest")
            .body
    };
    let config = &manifest("ConfigMap")["data"];
    std::fs::write(&pin, config["pin.json"].as_str().expect("pin")).expect("write public pin");
    let local = TcpListener::bind("127.0.0.1:0").expect("loopback link");
    let link = format!("port:{}", local.local_addr().expect("address"));
    let pod = &manifest("Deployment")["spec"]["template"]["spec"];
    let server = &pod["containers"][0];
    assert_eq!(server["env"][0]["name"], "EVER_APP_GATEWAY_STORE");
    let mut args: Vec<String> =
        serde_json::from_value(server["args"].clone()).expect("gateway arguments");
    let (pairs, remainder) = args[1..].as_chunks_mut::<2>();
    assert!(remainder.is_empty());
    for pair in pairs {
        pair[1] = match pair[0].as_str() {
            "--pin" => pin.display().to_string(),
            "--schema" => schema.clone(),
            "--keys" => "-".into(),
            "--front" => "port:127.0.0.1:0".into(),
            "--services" => "127.0.0.1:0".into(),
            "--link" => link.clone(),
            _ => continue,
        };
    }
    let mut first = start(&args, address);
    let mut second = start(&args, address);
    assert_eq!(verify(&mut first), verify(&mut second));
    drain(first);
    drain(second);
    db.done().await;
    std::fs::remove_file(pin).expect("remove this test's public pin");
}
