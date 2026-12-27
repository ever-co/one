use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use ever_one_node_proto::runtime::{EDGE_GATE, EDGE_GATE_SESSION};
use serde_json::{Value, json};

use super::{CALLBACK_PATH, COOKIE, Gate, serve_connection};
use crate::link::{AskError, Asker};

/// One's answers to the gate's asks, as a test sets them; down when the link is.
#[derive(Default)]
struct One {
    asks: Mutex<Vec<(String, Value)>>,
    verdict: Mutex<Value>,
    session: Mutex<Option<Value>>,
    down: AtomicBool,
}

impl One {
    fn asked(&self) -> Vec<(String, Value)> {
        self.asks.lock().unwrap().clone()
    }
}

#[async_trait]
impl Asker for One {
    async fn ask(&self, kind: &str, payload: Value) -> Result<Value, AskError> {
        if self.down.load(Ordering::SeqCst) {
            return Err(AskError::NotAnswered(kind.to_owned()));
        }
        self.asks.lock().unwrap().push((kind.to_owned(), payload));
        match kind {
            EDGE_GATE => Ok(self.verdict.lock().unwrap().clone()),
            EDGE_GATE_SESSION => self
                .session
                .lock()
                .unwrap()
                .clone()
                .ok_or(AskError::Refused {
                    code: "not_found".into(),
                    message: "the sign-in code is unknown, used or past its minute".into(),
                }),
            _ => Err(AskError::NotAnswered(kind.to_owned())),
        }
    }
}

fn gate() -> (Arc<One>, Gate) {
    let one = Arc::new(One::default());
    (one.clone(), Gate::new(one))
}

/// Spec H06 decision 4a: a visitor without the cookie is sent to sign in, and the ask names the
/// route, the host and the path, never a token it does not have.
#[tokio::test]
async fn a_visitor_without_the_cookie_is_sent_to_sign_in() {
    let (one, gate) = gate();
    *one.verdict.lock().unwrap() =
        json!({ "allow": false, "location": "https://one.test/gate?host=app.test&return=/a" });
    let reply = gate
        .check("env/res/web", "app.test", "/a", Some("theme=dark"))
        .await;
    assert_eq!(reply.status, 302);
    assert_eq!(
        reply.header("location"),
        Some("https://one.test/gate?host=app.test&return=/a")
    );
    assert!(reply.header("set-cookie").is_none(), "nothing to clear");
    let asked = one.asked();
    assert_eq!(asked[0].0, EDGE_GATE);
    assert_eq!(
        asked[0].1,
        json!({ "route": "env/res/web", "host": "app.test", "uri": "/a" })
    );
}

/// A passing token is kept a minute per route, so a link that drops signs nobody out; a token
/// the agent never saw pass is not let in without One.
#[tokio::test]
async fn a_passing_token_is_kept_so_a_dropped_link_signs_nobody_out() {
    let (one, gate) = gate();
    *one.verdict.lock().unwrap() = json!({ "allow": true, "account": "acc_1" });
    let cookies = format!("theme=dark; {COOKIE}=tok-1");
    let first = gate.check("r", "app.test", "/", Some(&cookies)).await;
    assert_eq!(
        (first.status, first.header("x-ever-account")),
        (200, Some("acc_1"))
    );
    assert_eq!(one.asked()[0].1["token"], "tok-1");
    one.down.store(true, Ordering::SeqCst);
    let again = gate.check("r", "app.test", "/", Some(&cookies)).await;
    assert_eq!(again.status, 200, "kept");
    assert_eq!(one.asked().len(), 1, "asked once");
    let other = format!("{COOKIE}=tok-2");
    let unknown = gate.check("r", "app.test", "/", Some(&other)).await;
    assert_eq!(
        unknown.status, 503,
        "One is needed for a token not seen pass"
    );
    let elsewhere = gate.check("r2", "app.test", "/", Some(&cookies)).await;
    assert_eq!(elsewhere.status, 503, "kept per route");
}

/// A token that no longer passes is cleared as the visitor is sent to sign in; a member
/// without the role is told why, on a page that escapes what it says.
#[tokio::test]
async fn a_stale_token_is_cleared_and_a_member_without_the_role_is_told_why() {
    let (one, gate) = gate();
    let cookies = format!("{COOKIE}=old");
    *one.verdict.lock().unwrap() =
        json!({ "allow": false, "location": "https://one.test/gate?host=app.test&return=/" });
    let stale = gate.check("r", "app.test", "/", Some(&cookies)).await;
    assert_eq!(stale.status, 302);
    assert!(
        stale
            .header("set-cookie")
            .is_some_and(|c| c.starts_with(&format!("{COOKIE}=;")) && c.contains("Max-Age=0")),
        "{stale:?}"
    );
    *one.verdict.lock().unwrap() =
        json!({ "allow": false, "reason": "this app lets in <b>admin</b>; yours is member" });
    let denied = gate.check("r", "app.test", "/", Some(&cookies)).await;
    assert_eq!(denied.status, 403);
    assert!(
        denied.body.contains("&lt;b&gt;admin&lt;/b&gt;"),
        "{}",
        denied.body
    );
    assert!(!denied.body.contains("<b>"));
    assert_eq!(denied.header("cache-control"), Some("no-store"));
}

/// The browser back from signing in gets the host's cookie (host-only, `HttpOnly`, `Secure`,
/// `SameSite=Lax`) and goes on to the path it asked for there, never off the host; a code One
/// refuses, or none, sets nothing.
#[tokio::test]
async fn the_callback_sets_the_hosts_cookie_and_stays_on_the_host() {
    let (one, gate) = gate();
    *one.session.lock().unwrap() = Some(json!({ "token": "tok-9", "max_age_s": 3600 }));
    let back = gate
        .callback("app.test", "code=abc&return=%2Fadmin%3Ftab%3D1")
        .await;
    assert_eq!(back.status, 302);
    assert_eq!(back.header("location"), Some("/admin?tab=1"));
    let want = format!("{COOKIE}=tok-9; Path=/; Max-Age=3600; HttpOnly; Secure; SameSite=Lax");
    assert_eq!(back.header("set-cookie"), Some(want.as_str()));
    assert_eq!(
        one.asked()[0],
        (
            EDGE_GATE_SESSION.to_owned(),
            json!({ "host": "app.test", "code": "abc" })
        )
    );
    for elsewhere in [
        "%2F%2Fevil.test",
        "https%3A%2F%2Fevil.test",
        "%2F%5Cevil.test",
        "admin",
    ] {
        let off = gate
            .callback("app.test", &format!("code=abc&return={elsewhere}"))
            .await;
        assert_eq!(off.header("location"), Some("/"), "{elsewhere}");
    }
    *one.session.lock().unwrap() = None;
    let refused = gate.callback("app.test", "code=used&return=%2F").await;
    assert_eq!(refused.status, 403);
    assert!(refused.header("set-cookie").is_none());
    let incomplete = gate.callback("app.test", "return=%2F").await;
    assert_eq!(incomplete.status, 400);
}

/// The proxy speaks HTTP/1.1 to it: a check names the route and the path in headers, the host
/// from the forwarded host; a callback is answered on its own path; anything else is a `404`.
#[tokio::test]
async fn the_proxy_talks_http_to_it() {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    let (one, gate) = gate();
    *one.verdict.lock().unwrap() =
        json!({ "allow": false, "location": "https://one.test/gate?host=app.test&return=/x" });
    let gate = Arc::new(gate);
    let send = |request: String| {
        let gate = gate.clone();
        async move {
            let (mut client, server) = tokio::io::duplex(64 * 1024);
            let connection = tokio::spawn(serve_connection(server, gate));
            client.write_all(request.as_bytes()).await.unwrap();
            let mut answer = String::new();
            client.read_to_string(&mut answer).await.unwrap();
            let _ = connection.await;
            answer
        }
    };
    let check = send(
        "GET /.ever/gate HTTP/1.1\r\nHost: gate\r\nX-Forwarded-Host: App.Test:443\r\n\
         X-Ever-Route: env/res/web\r\nX-Forwarded-Uri: /x\r\nConnection: close\r\n\r\n"
            .to_owned(),
    )
    .await;
    assert!(check.starts_with("HTTP/1.1 302"), "{check}");
    assert!(
        check.contains("location: https://one.test/gate?host=app.test&return=/x"),
        "{check}"
    );
    assert_eq!(
        one.asked()[0].1["host"],
        "app.test",
        "the host, lowercased, without its port"
    );
    let callback = send(format!(
        "GET {CALLBACK_PATH} HTTP/1.1\r\nHost: app.test\r\nConnection: close\r\n\r\n"
    ))
    .await;
    assert!(callback.starts_with("HTTP/1.1 400"), "{callback}");
    let other =
        send("GET /elsewhere HTTP/1.1\r\nHost: app.test\r\nConnection: close\r\n\r\n".to_owned())
            .await;
    assert!(other.starts_with("HTTP/1.1 404"), "{other}");
}
