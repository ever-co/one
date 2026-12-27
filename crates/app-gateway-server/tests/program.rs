//! The program `ever-app-gateway serve` as its parent starts it in the local profile (decision 10): sealing
//! keys on standard input, a file store, a port. It says it is ready on standard output, answers, and ends
//! cleanly when standard input ends, so it never outlives its parent.
#![allow(clippy::expect_used, clippy::panic, reason = "this is a test")]

use std::io::{BufRead as _, BufReader, Write as _};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde_json::{Value, json};

/// Five times the slowest start and end seen on a loaded machine.
const MOMENT: Duration = Duration::from_secs(30);

#[test]
fn the_program_serves_and_ends_with_its_input() {
    let folder = std::env::temp_dir().join(format!(
        "ever-gateway-program-{}",
        ulid::Ulid::new().to_string().to_lowercase()
    ));
    std::fs::create_dir_all(&folder).expect("a folder");
    let pin = folder.join("pin.json");
    // A key of the control plane that signs nothing here: the program starts without a document.
    let key = json!({
        "key": {
            "kty": "EC",
            "crv": "P-256",
            "x": "f83OJ3D2xF1Bg8vub9tLe1gHMzV76e8Tus9uPHvRVEU",
            "y": "x_FEzRu9m36HLN_tue659LNpXW6pCyStikYjKIWI5a0",
        },
        "owner": "cp_one",
    });
    std::fs::write(&pin, key.to_string()).expect("the pin");
    let store = format!("file:{}", folder.join("gateway.db").display());

    let mut program = Command::new(env!("CARGO_BIN_EXE_ever-app-gateway"))
        .args(["serve", "--gateway", "gtw_1", "--workspace", "wks_1"])
        .args([
            "--home",
            "apps.localhost",
            "--reach",
            "machine",
            "--keys",
            "-",
        ])
        .args(["--front", "port:127.0.0.1:0", "--local-port", "8443"])
        .args(["--services", "127.0.0.1:0"])
        .arg("--pin")
        .arg(&pin)
        .env("EVER_APP_GATEWAY_STORE", &store)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("the program starts");
    let mut input = program.stdin.take().expect("its input");
    let keys = format!("k1 {}\n\n", URL_SAFE_NO_PAD.encode([7_u8; 32]));
    input.write_all(keys.as_bytes()).expect("the keys");
    input.flush().expect("the keys");

    let output = program.stdout.take().expect("its output");
    let (said, ready) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut line = String::new();
        let _read = BufReader::new(output).read_line(&mut line);
        let _gone = said.send(line);
    });
    let line = ready.recv_timeout(MOMENT).expect("a ready line in time");
    let ready: Value = serde_json::from_str(&line).expect("JSON");
    assert_eq!(ready["ready"], true, "{line}");
    let front = ready["front"].as_str().expect("the front");
    let front = front.strip_prefix("port:").expect("a port");
    let services = ready["services"].as_str().expect("the services listener");
    assert!(services.starts_with("127.0.0.1:"), "{line}");
    assert_ne!(services, "127.0.0.1:0", "the port it got: {line}");

    // Without a document every app is unknown; the answer is the gateway's own.
    let mut stream = std::net::TcpStream::connect(front).expect("it listens");
    stream.set_read_timeout(Some(MOMENT)).expect("a timeout");
    stream
        .write_all(b"GET / HTTP/1.1\r\nHost: notes.localhost:8443\r\nConnection: close\r\n\r\n")
        .expect("written");
    let mut answer = String::new();
    std::io::Read::read_to_string(&mut stream, &mut answer).expect("an answer");
    assert!(answer.starts_with("HTTP/1.1 "), "{answer}");
    assert!(answer.contains("\"error\""), "{answer}");

    let ended = Instant::now();
    drop(input);
    loop {
        if let Some(status) = program.try_wait().expect("a status") {
            assert!(status.success(), "{status}");
            break;
        }
        assert!(
            ended.elapsed() < MOMENT,
            "the program did not end with its input"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    let _cleaned = std::fs::remove_dir_all(&folder);
}
