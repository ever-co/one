//! A-H67-31, its last part: a 5 GiB upload passes the server form with flat memory. The body goes to the app
//! as it comes; what is sent and not yet received stays small, and so does the peak of the program's memory.
//! A steady upload is never cut by the limit for a body that stops coming, short as it is here.
//! Alone in its program, so that no other test shares its memory.
#![allow(
    clippy::expect_used,
    clippy::panic,
    clippy::print_stderr,
    reason = "this is a test, and it says what it measured"
)]

mod running;

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use bytes::Bytes;
use futures_util::StreamExt as _;
use http_body_util::BodyExt as _;
use running::{App, Gateway, send, signed_in, to_notes};

use ever_one_app_gateway_server::serve::Limits;

const MIB: u64 = 1024 * 1024;

/// The upload of A-H67-31; `EVER_GATEWAY_UPLOAD_MIB` makes it smaller for a quick run.
const UPLOAD_MIB: u64 = 5 * 1024;

/// What may be sent and not yet received at any time: the buffers of both connections and of the
/// computer between them. A gateway that held the body would reach the whole upload.
const IN_FLIGHT_MOST: u64 = 256 * MIB;

/// How much the program's peak may grow while the upload passes.
const GROWTH_MOST: u64 = 256 * MIB;

/// The pieces the caller sends: one buffer, shared.
const PIECE: usize = 1024 * 1024;

/// The peak of this program's memory, where the computer says it.
fn peak() -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        let status = std::fs::read_to_string("/proc/self/status").ok()?;
        let line = status.lines().find(|line| line.starts_with("VmHWM:"))?;
        let kib: u64 = line.split_whitespace().nth(1)?.parse().ok()?;
        Some(kib * 1024)
    }
    #[cfg(windows)]
    {
        let id = std::process::id();
        let asked = std::process::Command::new("powershell")
            .args([
                "-NoProfile",
                "-Command",
                &format!("(Get-Process -Id {id}).PeakWorkingSet64"),
            ])
            .output()
            .ok()?;
        String::from_utf8(asked.stdout).ok()?.trim().parse().ok()
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    {
        None
    }
}

/// A body of `size` bytes in pieces; counts what was taken from it.
fn body(size: u64, taken: Arc<AtomicU64>) -> running::Body {
    let piece = Bytes::from(vec![b'x'; PIECE]);
    let pieces = size.div_ceil(PIECE as u64);
    let stream = futures_util::stream::iter(0..pieces).map(move |number| {
        let left = size - number * PIECE as u64;
        let length = usize::try_from(left.min(PIECE as u64)).expect("a piece");
        taken.fetch_add(length as u64, Ordering::Relaxed);
        Ok::<_, std::convert::Infallible>(hyper::body::Frame::data(piece.slice(..length)))
    });
    http_body_util::StreamBody::new(stream)
        .map_err(|never| match never {})
        .boxed_unsync()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_large_upload_passes_with_flat_memory() {
    let mib = std::env::var("EVER_GATEWAY_UPLOAD_MIB")
        .ok()
        .and_then(|mib| mib.parse().ok())
        .unwrap_or(UPLOAD_MIB);
    let size = mib * MIB;
    let app = App::start().await;
    // A short limit for a body that stops: a steady one never comes near it.
    let limits = Limits {
        body_idle: Duration::from_secs(5),
        ..Limits::default()
    };
    let gateway = Gateway::start(app.port, limits).await;
    let session = signed_in(&gateway.store, "ses_ben").await;

    // A first upload, so the peak before counts what any upload needs.
    let taken = Arc::new(AtomicU64::new(0));
    let first = to_notes(
        "POST",
        "/upload",
        Some(&session),
        body(16 * MIB, Arc::clone(&taken)),
    );
    let answer = send(gateway.front, first).await;
    assert_eq!(answer.status(), 200);
    answer.into_body().collect().await.expect("a body");
    let before = peak();

    app.received.store(0, Ordering::Relaxed);
    let taken = Arc::new(AtomicU64::new(0));
    let upload = to_notes(
        "POST",
        "/upload",
        Some(&session),
        body(size, Arc::clone(&taken)),
    );
    let sent = tokio::spawn(send(gateway.front, upload));
    let mut most = 0;
    while !sent.is_finished() {
        let in_flight = taken
            .load(Ordering::Relaxed)
            .saturating_sub(app.received.load(Ordering::Relaxed));
        most = most.max(in_flight);
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let answer = sent.await.expect("the task");
    assert_eq!(answer.status(), 200);
    let said = answer
        .into_body()
        .collect()
        .await
        .expect("a body")
        .to_bytes();
    assert_eq!(
        String::from_utf8_lossy(&said),
        size.to_string(),
        "the app got every byte"
    );
    assert!(
        most <= IN_FLIGHT_MOST,
        "{} MiB in flight at most",
        most / MIB
    );
    if let (Some(before), Some(after)) = (before, peak()) {
        let growth = after.saturating_sub(before);
        assert!(
            growth <= GROWTH_MOST,
            "the peak grew by {} MiB",
            growth / MIB
        );
        eprintln!(
            "{mib} MiB passed; at most {} MiB in flight; peak {} MiB before, {} MiB after",
            most / MIB,
            before / MIB,
            after / MIB
        );
    }
}
