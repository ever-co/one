//! Spec 037 / H16 (decision 33): with a heartbeat URL set, the worker's `observe.heartbeat` job
//! calls it; a URL that refuses the call is not retried (the next minute calls again).

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use serde_json::json;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

use super::{app_with, run_job};

/// A heartbeat fixture: counts the calls to `/beat` and answers 200, or 503 once `calls` passes
/// `fail_after`.
async fn fixture(calls: Arc<AtomicUsize>, fail_after: usize) -> u16 {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let calls = calls.clone();
            tokio::spawn(async move {
                let mut ask = [0u8; 2048];
                let n = stream.read(&mut ask).await.unwrap_or(0);
                let text = String::from_utf8_lossy(&ask[..n]);
                let status = if text.starts_with("GET /beat ") {
                    let seen = calls.fetch_add(1, Ordering::SeqCst) + 1;
                    if seen > fail_after {
                        "503 Service Unavailable"
                    } else {
                        "200 OK"
                    }
                } else {
                    "404 Not Found"
                };
                let answer =
                    format!("HTTP/1.1 {status}\r\ncontent-length: 0\r\nconnection: close\r\n\r\n");
                let _ = stream.write_all(answer.as_bytes()).await;
            });
        }
    });
    port
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_worker_calls_the_heartbeat_url_and_never_retries_a_refusal() {
    let calls = Arc::new(AtomicUsize::new(0));
    let port = fixture(calls.clone(), 1).await;
    let Some(app) = app_with(
        "http://localhost:8970",
        json!({ "observe": { "heartbeat_url": format!("http://127.0.0.1:{port}/beat") } }),
    )
    .await
    else {
        return;
    };
    run_job(&app, "observe.heartbeat").await;
    assert_eq!(calls.load(Ordering::SeqCst), 1, "one call a run");
    // The fixture refuses the next call: the job still ends, and calls once more next time.
    run_job(&app, "observe.heartbeat").await;
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    run_job(&app, "observe.heartbeat").await;
    assert_eq!(
        calls.load(Ordering::SeqCst),
        3,
        "a refusal is not retried within a run"
    );
}
