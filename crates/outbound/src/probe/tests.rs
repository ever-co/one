//! The probe against local fixtures: One's reach takes `localhost` only on a loopback
//! installation, a node's takes its own network but never link-local or metadata addresses.

use std::collections::BTreeMap;
use std::time::Duration;

use serde_json::json;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

use super::{MAX_REDIRECTS, Reach, Target, check, run, statuses};

const ONE_LOOPBACK: Reach = Reach::Public { loopback: true };
const ONE: Reach = Reach::Public { loopback: false };

/// Answers each connection on `ip` with `head` (status line and headers) and `body`.
async fn server_on(ip: &str, head: String, body: &'static str) -> u16 {
    let listener = tokio::net::TcpListener::bind((ip, 0)).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let head = head.clone();
            tokio::spawn(async move {
                let mut ask = [0u8; 2048];
                let _ = stream.read(&mut ask).await;
                let text = format!(
                    "HTTP/1.1 {head}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(text.as_bytes()).await;
            });
        }
    });
    port
}

async fn server(head: &str, body: &'static str) -> u16 {
    server_on("127.0.0.1", head.to_owned(), body).await
}

fn target(kind: &str, config: serde_json::Value) -> Target {
    let mut wire = json!({ "kind": kind });
    wire["config"] = config;
    serde_json::from_value(wire).unwrap()
}

async fn go(t: &Target, reach: Reach) -> super::Outcome {
    run(t, &BTreeMap::new(), reach, Duration::from_mins(1)).await
}

#[tokio::test]
async fn an_http_check_reads_the_status_and_the_text() {
    let port = server("200 OK", "all good").await;
    let url = format!("http://127.0.0.1:{port}/health");
    let ok = go(
        &target("http", json!({ "url": url, "contains": "good" })),
        ONE_LOOPBACK,
    )
    .await;
    assert!(ok.ok, "{ok:?}");
    assert_eq!(ok.status, Some(200));
    let missing = go(
        &target("http", json!({ "url": url, "contains": "bad" })),
        ONE_LOOPBACK,
    )
    .await;
    assert!(missing.error.unwrap().contains("expected text"));
    let forbidden = go(
        &target("http", json!({ "url": url, "not_contains": "good" })),
        ONE_LOOPBACK,
    )
    .await;
    assert!(!forbidden.ok);
    let port = server("503 Service Unavailable", "").await;
    let down = go(
        &target(
            "http",
            json!({ "url": format!("http://127.0.0.1:{port}/") }),
        ),
        ONE_LOOPBACK,
    )
    .await;
    assert_eq!(
        (down.ok, down.status, down.error.as_deref()),
        (false, Some(503), Some("status 503, not 200-399"))
    );
}

#[tokio::test]
async fn redirects_are_followed_five_times_and_checked_each_time() {
    let end = server("200 OK", "here").await;
    let hop = server(
        &format!("302 Found\r\nlocation: http://127.0.0.1:{end}/"),
        "",
    )
    .await;
    let followed = go(
        &target("http", json!({ "url": format!("http://127.0.0.1:{hop}/") })),
        ONE_LOOPBACK,
    )
    .await;
    assert!(followed.ok, "{followed:?}");
    // A server that redirects to itself forever.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut ask = [0u8; 2048];
                let _ = stream.read(&mut ask).await;
                let text = format!(
                    "HTTP/1.1 302 Found\r\nlocation: http://127.0.0.1:{port}/again\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
                );
                let _ = stream.write_all(text.as_bytes()).await;
            });
        }
    });
    let looping = go(
        &target(
            "http",
            json!({ "url": format!("http://127.0.0.1:{port}/") }),
        ),
        ONE_LOOPBACK,
    )
    .await;
    assert_eq!(
        looping.error.as_deref(),
        Some(format!("more than {MAX_REDIRECTS} redirects").as_str())
    );
    // A redirect to a private address is refused at One's reach.
    let private = server("301 Moved\r\nlocation: https://10.1.2.3/", "").await;
    let refused = go(
        &target(
            "http",
            json!({ "url": format!("http://127.0.0.1:{private}/") }),
        ),
        ONE_LOOPBACK,
    )
    .await;
    assert!(
        refused
            .error
            .as_deref()
            .unwrap_or_default()
            .starts_with("a redirect:"),
        "{refused:?}"
    );
}

/// A-H16-12's control: a fixture on another loopback address stands for the workspace's private
/// network. One's reach refuses it; a node's reaches it, over plain http too.
#[tokio::test]
async fn a_node_reaches_its_private_network_and_one_does_not() {
    let port = server_on("127.0.0.2", "200 OK".into(), "inside").await;
    let url = format!("http://127.0.0.2:{port}/");
    let t = target("http", json!({ "url": url }));
    assert!(
        check(&t, ONE_LOOPBACK).is_err(),
        "One reaches public addresses only"
    );
    assert!(!go(&t, ONE_LOOPBACK).await.ok);
    assert!(check(&t, Reach::Private).is_ok());
    let inside = go(&t, Reach::Private).await;
    assert!(inside.ok, "{inside:?}");
    let tcp = target("tcp", json!({ "host": "127.0.0.2", "port": port }));
    assert!(check(&tcp, ONE).is_err());
    assert!(go(&tcp, Reach::Private).await.ok);
    // Never a metadata address, from anywhere.
    for t in [
        target(
            "http",
            json!({ "url": "http://169.254.169.254/latest/meta-data/" }),
        ),
        target("tcp", json!({ "host": "169.254.169.254", "port": 80 })),
    ] {
        assert!(check(&t, Reach::Private).is_err(), "{t:?}");
        assert!(!go(&t, Reach::Private).await.ok, "{t:?}");
    }
}

#[tokio::test]
async fn a_closed_port_fails_and_a_dns_check_never_tells_a_reserved_answer() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    let closed = go(
        &target("tcp", json!({ "host": "127.0.0.1", "port": port })),
        ONE_LOOPBACK,
    )
    .await;
    assert!(!closed.ok);
    let dns = target("dns", json!({ "name": "localhost" }));
    assert!(go(&dns, ONE_LOOPBACK).await.ok);
    assert!(
        go(&dns, Reach::Private).await.ok,
        "a node's network is its own"
    );
    assert_eq!(
        go(&dns, ONE).await.error.as_deref(),
        Some("the name resolves to a reserved address")
    );
}

#[test]
fn targets_read_as_a_kind_and_a_config_and_are_checked_for_their_reach() {
    let t = target("tls", json!({ "host": "shop.example" }));
    assert_eq!(
        serde_json::to_value(&t).unwrap(),
        json!({ "kind": "tls", "config": { "host": "shop.example", "port": 443 } })
    );
    for (kind, config, why) in [
        ("http", json!({ "url": "http://shop.example/" }), "https"),
        ("http", json!({ "url": "https://10.0.0.5/" }), "url"),
        (
            "http",
            json!({ "url": "https://a.example/", "expect": "600" }),
            "expect",
        ),
        (
            "http",
            json!({ "url": "https://a.example/", "method": "HEAD", "contains": "ok" }),
            "HEAD",
        ),
        (
            "tcp",
            json!({ "host": "192.168.1.4", "port": 22 }),
            "public",
        ),
        ("tcp", json!({ "host": "localhost", "port": 22 }), "public"),
        ("tcp", json!({ "host": "a b", "port": 22 }), "host name"),
        ("tls", json!({ "host": "a.example", "port": 0 }), "port"),
        ("dns", json!({ "name": "1.1.1.1" }), "a name"),
    ] {
        let e = check(&target(kind, config), ONE).unwrap_err();
        assert!(e.contains(why), "{kind}: {e}");
    }
    // A node may reach its own network, and plain http.
    assert!(
        check(
            &target("tcp", json!({ "host": "192.168.1.4", "port": 22 })),
            Reach::Private
        )
        .is_ok()
    );
    assert!(
        check(
            &target("http", json!({ "url": "http://10.0.0.5:8080/health" })),
            Reach::Private
        )
        .is_ok()
    );
    assert_eq!(statuses("200, 204-206").unwrap(), [(200, 200), (204, 206)]);
    for bad in ["", "abc", "399-200", "99", "200-700"] {
        assert!(statuses(bad).is_err(), "{bad}");
    }
}
