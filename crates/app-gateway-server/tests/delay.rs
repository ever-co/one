//! A-H67-31, its first part: the delay that the gateway adds is at most 15 ms at the median and 50 ms at
//! the 99th percentile, at 500 requests a second, with 10,000 sessions in the store. The same requests go
//! to the app straight and through the gateway, side by side, over connections that are kept as the entry
//! in front keeps them; the added delay is the difference.
//!
//! Run `cargo test --test delay -- --ignored` on its own, as the `gateway-suite` job does.
//! If the direct median or p99 exceeds its limit, the test waits [`AGAIN_AFTER`] and
//! tries once more. A second overloaded run fails as inconclusive. The test also
//! reports peak file descriptor and concurrent request pair counts.
//! The test reports unsuccessful responses and requires a 200 response through the
//! gateway for every request in a valid measurement.
#![allow(
    clippy::expect_used,
    clippy::panic,
    clippy::print_stderr,
    clippy::cast_precision_loss,
    reason = "this is a test, and it says what it measured"
)]

mod running;

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use http_body_util::BodyExt as _;
use hyper::StatusCode;
use running::{App, Body, Gateway, connect, empty, seeded, to_notes};
use tokio::sync::Mutex;

use ever_one_app_gateway_server::serve::Limits;

const SESSIONS: usize = 10_000;
const RATE: u64 = 500;
const SECONDS: u64 = 10;
const MEDIAN_MOST: Duration = Duration::from_millis(15);
const P99_MOST: Duration = Duration::from_millis(50);
/// Above this median straight to the app, the computer is loaded and the measurement does not count.
const LOADED: Duration = Duration::from_millis(5);
/// The direct path also needs a stable tail for a valid comparison.
const STRAIGHT_P99_MOST: Duration = Duration::from_millis(20);
/// The wait before the one more measurement on a loaded computer.
const AGAIN_AFTER: Duration = Duration::from_secs(30);

/// Kept connections to one listener, as the entry in front keeps them.
struct Kept {
    to: SocketAddr,
    idle: Mutex<Vec<hyper::client::conn::http1::SendRequest<Body>>>,
}

impl Kept {
    fn new(to: SocketAddr) -> Arc<Self> {
        Arc::new(Self {
            to,
            idle: Mutex::new(Vec::new()),
        })
    }

    /// The time from sending the request to the end of its answer, and what the answer was when it was
    /// not 200.
    async fn time(&self, session: &str) -> (Duration, Option<String>) {
        let kept = self.idle.lock().await.pop();
        let mut send = match kept {
            Some(send) => send,
            None => connect(self.to).await,
        };
        if send.ready().await.is_err() {
            // The other end closed a kept connection: the gateway closes one that waits longer than
            // `HEAD_TIME_MOST` for its next request. The entry in front opens another; so does this.
            send = connect(self.to).await;
            send.ready().await.expect("ready");
        }
        let begun = Instant::now();
        let answer = send
            .send_request(to_notes("GET", "/", Some(session), empty()))
            .await
            .expect("an answer");
        let status = answer.status();
        let body = answer
            .into_body()
            .collect()
            .await
            .expect("a body")
            .to_bytes();
        let took = begun.elapsed();
        self.idle.lock().await.push(send);
        (
            took,
            (status != StatusCode::OK).then(|| refusal(status, &body)),
        )
    }
}

/// An answer that is not 200, as `503 gateway_unavailable`: its status and the gateway's code.
fn refusal(status: StatusCode, body: &[u8]) -> String {
    let body = serde_json::from_slice::<serde_json::Value>(body).unwrap_or_default();
    let code = body["error"]["code"].as_str().unwrap_or("without a code");
    format!("{} {code}", status.as_u16())
}

/// One measurement: the times straight and through the gateway, and how often the gateway answered
/// other than 200, by what it answered.
struct Measured {
    straight: Vec<Duration>,
    through: Vec<Duration>,
    refused: BTreeMap<String, usize>,
}

/// The descriptors the test process has open now (Linux; none elsewhere), without the one that
/// reads them.
fn open_files() -> Option<usize> {
    std::fs::read_dir("/proc/self/fd")
        .ok()
        .map(|open| open.count().saturating_sub(1))
}

/// Each request pair can hold six socket endpoints. Slower responses keep more pairs
/// open at the same time.
#[cfg(unix)]
fn room() {
    use nix::sys::resource::{Resource, getrlimit, setrlimit};
    let (_, hard) = getrlimit(Resource::RLIMIT_NOFILE).expect("the limit");
    let wanted = 65_536.min(hard);
    setrlimit(Resource::RLIMIT_NOFILE, wanted, hard).expect("more files");
}

#[cfg(not(unix))]
fn room() {}

/// The test process's limit of open files, as its line of `/proc/self/limits` says it (Linux).
fn open_files_limit() -> Option<String> {
    let limits = std::fs::read_to_string("/proc/self/limits").ok()?;
    limits
        .lines()
        .find(|line| line.starts_with("Max open files"))
        .map(|line| line.split_whitespace().collect::<Vec<_>>().join(" "))
}

/// The most descriptors the test process had open, sampled every 20 ms, and the most request
/// pairs in flight; said when it is dropped, so a test that fails says them too.
struct Watch {
    files: Arc<AtomicUsize>,
    in_flight: Arc<AtomicUsize>,
    most_in_flight: Arc<AtomicUsize>,
    sampler: tokio::task::JoinHandle<()>,
}

impl Watch {
    fn start() -> Self {
        let files = Arc::new(AtomicUsize::new(open_files().unwrap_or_default()));
        let most = Arc::clone(&files);
        let sampler = tokio::spawn(async move {
            loop {
                if let Some(open) = open_files() {
                    most.fetch_max(open, Ordering::Relaxed);
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        });
        Self {
            files,
            in_flight: Arc::default(),
            most_in_flight: Arc::default(),
            sampler,
        }
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        self.sampler.abort();
        eprintln!(
            "open files: at most {} ({}); request pairs in flight: at most {}",
            self.files.load(Ordering::Relaxed),
            open_files_limit().unwrap_or_else(|| "no limit read".to_owned()),
            self.most_in_flight.load(Ordering::Relaxed),
        );
    }
}

fn at(times: &mut [Duration], share: f64) -> Duration {
    times.sort_unstable();
    let last = times.len() - 1;
    let index = ((last as f64) * share).round();
    // The index is within the list: share is at most 1.
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "see above"
    )]
    let index = index as usize;
    times[index.min(last)]
}

/// Ten seconds at [`RATE`]: at each tick one session's request goes straight and through the gateway at
/// the same moment, so both see the same load.
async fn measure(
    sessions: &Arc<Vec<String>>,
    straight: &Arc<Kept>,
    through: &Arc<Kept>,
    watch: &Watch,
) -> Measured {
    let mut ticks = tokio::time::interval(Duration::from_micros(1_000_000 / RATE));
    let mut asked = Vec::new();
    for number in 0..usize::try_from(RATE * SECONDS).expect("a count") {
        ticks.tick().await;
        let sessions = Arc::clone(sessions);
        let (straight, through) = (Arc::clone(straight), Arc::clone(through));
        let (in_flight, most) = (
            Arc::clone(&watch.in_flight),
            Arc::clone(&watch.most_in_flight),
        );
        asked.push(tokio::spawn(async move {
            let now = in_flight.fetch_add(1, Ordering::Relaxed) + 1;
            most.fetch_max(now, Ordering::Relaxed);
            let session = &sessions[(number * 7_919) % SESSIONS];
            let (straight, through) = tokio::join!(straight.time(session), through.time(session));
            in_flight.fetch_sub(1, Ordering::Relaxed);
            (straight, through)
        }));
    }
    let mut measured = Measured {
        straight: Vec::with_capacity(asked.len()),
        through: Vec::with_capacity(asked.len()),
        refused: BTreeMap::new(),
    };
    for one in asked {
        let ((straight, app), (through, gateway)) = one.await.expect("the task");
        assert!(app.is_none(), "the app, straight, answered {app:?}");
        measured.straight.push(straight);
        measured.through.push(through);
        if let Some(answer) = gateway {
            *measured.refused.entry(answer).or_default() += 1;
        }
    }
    measured
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "a minute of seeding and ten seconds at 500 requests a second: run alone"]
async fn the_gateway_adds_little_delay_at_five_hundred_requests_a_second() {
    room();
    eprintln!(
        "open files at the start: {:?} ({})",
        open_files(),
        open_files_limit().unwrap_or_else(|| "no limit read".to_owned())
    );
    let watch = Watch::start();
    let app = App::start().await;
    let gateway = Gateway::start(app.port, Limits::default()).await;
    let begun = Instant::now();
    let sessions = Arc::new(seeded(&gateway.store, SESSIONS).await);
    eprintln!("{SESSIONS} sessions seeded in {:?}", begun.elapsed());
    let straight = Kept::new(SocketAddr::from(([127, 0, 0, 1], app.port)));
    let through = Kept::new(gateway.front);

    // A first round, so both have their connections; what it answers does not count.
    for number in 0..200 {
        let session = &sessions[number % SESSIONS];
        straight.time(session).await;
        through.time(session).await;
    }

    let mut measured = measure(&sessions, &straight, &through, &watch).await;
    let mut busy = at(&mut measured.straight, 0.5);
    let mut p99 = at(&mut measured.straight, 0.99);
    if busy > LOADED || p99 > STRAIGHT_P99_MOST {
        eprintln!(
            "loaded (straight median {busy:?}, p99 {p99:?}, non-200 responses: {:?}), retrying in {AGAIN_AFTER:?}",
            measured.refused
        );
        tokio::time::sleep(AGAIN_AFTER).await;
        measured = measure(&sessions, &straight, &through, &watch).await;
        busy = at(&mut measured.straight, 0.5);
        p99 = at(&mut measured.straight, 0.99);
        assert!(
            busy <= LOADED && p99 <= STRAIGHT_P99_MOST,
            "inconclusive: loaded (straight median {busy:?}, p99 {p99:?}, non-200 responses: {:?})",
            measured.refused
        );
    }
    assert!(
        measured.refused.is_empty(),
        "the computer was not loaded (straight median {busy:?}), and the gateway answered other than 200: {:?}",
        measured.refused
    );
    let (mut straight_times, mut through_times) = (measured.straight, measured.through);
    let added_median = at(&mut through_times, 0.5).saturating_sub(at(&mut straight_times, 0.5));
    let added_p99 = at(&mut through_times, 0.99).saturating_sub(at(&mut straight_times, 0.99));
    eprintln!(
        "straight: median {:?}, p99 {:?}; through the gateway: median {:?}, p99 {:?}; added {added_median:?} and {added_p99:?}",
        at(&mut straight_times, 0.5),
        at(&mut straight_times, 0.99),
        at(&mut through_times, 0.5),
        at(&mut through_times, 0.99),
    );
    assert!(
        added_median <= MEDIAN_MOST,
        "{added_median:?} added at the median"
    );
    assert!(
        added_p99 <= P99_MOST,
        "{added_p99:?} added at the 99th percentile"
    );
}
