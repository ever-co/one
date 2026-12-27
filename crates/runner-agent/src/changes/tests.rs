//! The agent's side of the change feed: what it says to One, and when it opens its feed again. The
//! clock is paused: the tests let time pass instead of shortening it.

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use ever_one_discovery_api::{CHANGED_EVENT, Feed, NotWatched, Watch};
use ever_one_node_proto::Frame;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use super::{FIRST_REOPEN, LONGEST, LONGEST_REOPEN, QUIET, STEADY, follow};
use crate::link::Outbox;

/// A feed that says a change after each of `steps` (each from the one before), then ends or
/// stays open. Cancel-safe, as a feed must be: a wait cut short is taken up where it was.
struct Scripted {
    steps: VecDeque<Duration>,
    ends: bool,
    at: Option<Instant>,
}

#[async_trait]
impl Feed for Scripted {
    async fn next(&mut self) -> bool {
        let Some(&after) = self.steps.front() else {
            if !self.ends {
                std::future::pending::<()>().await;
            }
            return false;
        };
        let at = *self.at.get_or_insert_with(|| Instant::now() + after);
        tokio::time::sleep_until(at).await;
        self.steps.pop_front();
        self.at = None;
        true
    }
}

/// How one attempt to open a feed goes: the feed's steps and whether it ends after them, or why
/// it does not open.
type Opening = Result<(Vec<Duration>, bool), NotWatched>;

/// A host whose feed opens as `opens` says, one entry per attempt (the last one repeats).
struct Host {
    opens: Mutex<VecDeque<Opening>>,
    /// When each attempt was made.
    at: Mutex<Vec<Instant>>,
}

impl Host {
    fn new(opens: Vec<Opening>) -> Arc<Self> {
        Arc::new(Self {
            opens: Mutex::new(opens.into()),
            at: Mutex::default(),
        })
    }

    fn opened(&self) -> usize {
        self.at.lock().unwrap().len()
    }

    /// When each attempt was made, from `start`.
    fn attempts(&self, start: Instant) -> Vec<Duration> {
        self.at
            .lock()
            .unwrap()
            .iter()
            .map(|at| *at - start)
            .collect()
    }
}

#[async_trait]
impl Watch for Host {
    async fn open(&self) -> Result<Box<dyn Feed>, NotWatched> {
        self.at.lock().unwrap().push(Instant::now());
        let next = {
            let mut opens = self.opens.lock().unwrap();
            if opens.len() > 1 {
                opens.pop_front()
            } else {
                opens.front().cloned()
            }
        };
        let (steps, ends) = next.unwrap_or(Err(NotWatched::Silent))?;
        Ok(Box::new(Scripted {
            steps: steps.into(),
            ends,
            at: None,
        }))
    }
}

/// Checks that `frame` is an `inventory.changed` that carries nothing.
fn check(frame: &Frame) {
    match frame {
        Frame::Event(event) => {
            assert_eq!(event.kind, CHANGED_EVENT);
            assert!(event.data.is_null(), "the event carries nothing");
            assert!(event.task.is_none());
        }
        other => panic!("not an event: {other:?}"),
    }
}

/// The link is up: a writer takes each frame out of `outbox` as it comes and sends it. Answers
/// how many were sent.
fn link_up(outbox: &Arc<Outbox>) -> Arc<AtomicUsize> {
    let sent = Arc::new(AtomicUsize::new(0));
    let (outbox, count) = (outbox.clone(), sent.clone());
    tokio::spawn(async move {
        let mut rx = outbox.control_rx.lock().await;
        while let Some(frame) = rx.recv().await {
            check(&frame);
            outbox.taken(std::slice::from_ref(&frame));
            count.fetch_add(1, Ordering::SeqCst);
        }
    });
    sent
}

/// How many frames wait in `outbox` while the link is down (each checked, none taken).
async fn waiting(outbox: &Outbox) -> Vec<Frame> {
    let mut rx = outbox.control_rx.lock().await;
    let mut frames = Vec::new();
    while let Ok(frame) = rx.try_recv() {
        check(&frame);
        frames.push(frame);
    }
    frames
}

/// A storm: `n` changes `every` apart, from `start`.
fn storm(start: Duration, n: usize, every: Duration) -> Vec<Duration> {
    std::iter::once(start)
        .chain(std::iter::repeat_n(every, n.saturating_sub(1)))
        .collect()
}

/// One engine event storm is one `inventory.changed`: a thousand changes 10 ms apart (ten seconds
/// of them) are said once per [`LONGEST`] at most, and a burst of three is said once, [`QUIET`]
/// after its last change. The first open says one change, at once: the host may have changed while
/// the agent was not running.
#[tokio::test(start_paused = true)]
async fn a_storm_of_changes_is_said_once_per_burst() {
    let outbox = Arc::new(Outbox::new());
    let sent = link_up(&outbox);
    let cancel = CancellationToken::new();
    // Three changes, quiet, then the storm.
    let mut steps = storm(Duration::from_secs(1), 3, Duration::from_millis(100));
    steps.extend(storm(
        Duration::from_secs(30),
        1_000,
        Duration::from_millis(10),
    ));
    let host = Host::new(vec![Ok((steps, false))]);
    let task = tokio::spawn(follow(host.clone(), outbox.clone(), cancel.clone()));
    tokio::time::sleep(Duration::from_millis(10)).await;
    assert_eq!(sent.load(Ordering::SeqCst), 1, "the first open, at once");
    // The burst of three ends at 1.2 s; it is said at 1.2 s + QUIET, and not 50 ms before.
    tokio::time::sleep(Duration::from_millis(1_140) + QUIET).await;
    assert_eq!(
        sent.load(Ordering::SeqCst),
        1,
        "not before the feed was quiet"
    );
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(sent.load(Ordering::SeqCst), 2, "the burst of three, once");
    // The storm: 31.2 s to 41.19 s, never quiet for a second.
    tokio::time::sleep(Duration::from_secs(60)).await;
    let storm = sent.load(Ordering::SeqCst) - 2;
    let most = usize::try_from(10_000 / LONGEST.as_millis()).unwrap() + 1;
    assert!(
        (1..=most).contains(&storm),
        "ten seconds of changes, said at most once per {LONGEST:?}: {storm}"
    );
    assert_eq!(host.opened(), 1);
    cancel.cancel();
    task.await.unwrap();
}

/// A feed that ends (the engine restarted) is opened again, and opening it again says one change:
/// what changed while it was closed (the engine stopped and started containers) was not seen.
#[tokio::test(start_paused = true)]
async fn a_feed_opened_again_says_one_change_for_what_it_missed() {
    let outbox = Arc::new(Outbox::new());
    let sent = link_up(&outbox);
    let cancel = CancellationToken::new();
    let host = Host::new(vec![
        Ok((vec![Duration::from_secs(1)], true)),
        Ok((Vec::new(), false)),
    ]);
    let start = Instant::now();
    let task = tokio::spawn(follow(host.clone(), outbox.clone(), cancel.clone()));
    tokio::time::sleep(Duration::from_secs(120)).await;
    assert_eq!(
        host.attempts(start),
        [Duration::ZERO, Duration::from_secs(1) + FIRST_REOPEN],
        "opened again once, FIRST_REOPEN after the feed ended"
    );
    assert_eq!(
        sent.load(Ordering::SeqCst),
        3,
        "one for opening it, the feed's change, and one for opening it again"
    );
    cancel.cancel();
    task.await.unwrap();
}

/// A feed that does not open (the engine is not up yet at boot, its socket is not there, this
/// process may not open it, the engine refuses the stream) is tried again after 1, 2, 4, 8, 16 s,
/// then every [`LONGEST_REOPEN`] until it opens. Opening then says one change, and its changes are
/// said as they come.
#[tokio::test(start_paused = true)]
async fn a_feed_that_does_not_open_is_tried_again_until_it_does() {
    for why in [
        NotWatched::Absent,
        NotWatched::Denied,
        NotWatched::Silent,
        NotWatched::Refused("HTTP 404".into()),
    ] {
        let outbox = Arc::new(Outbox::new());
        let sent = link_up(&outbox);
        let cancel = CancellationToken::new();
        let mut opens: Vec<Opening> = vec![Err(why.clone()); 7];
        opens.push(Ok((vec![Duration::from_secs(10)], false)));
        let host = Host::new(opens);
        let start = Instant::now();
        let task = tokio::spawn(follow(host.clone(), outbox.clone(), cancel.clone()));
        tokio::time::sleep(Duration::from_secs(200)).await;
        assert_eq!(
            host.attempts(start),
            [0, 1, 3, 7, 15, 31, 61, 91].map(Duration::from_secs),
            "{why}: 1, 2, 4, 8, 16 s apart, then every LONGEST_REOPEN"
        );
        assert!(!task.is_finished(), "{why}: still watching");
        assert_eq!(
            sent.load(Ordering::SeqCst),
            2,
            "{why}: one change for opening, then the feed's own"
        );
        cancel.cancel();
        task.await.unwrap();
    }
}

/// What is logged at info and above on this thread while it lives (a paused `#[tokio::test]`
/// runs its tasks on the thread that started it).
struct Logged {
    text: Arc<Mutex<Vec<u8>>>,
    _guard: tracing::subscriber::DefaultGuard,
}

impl Logged {
    fn capture() -> Self {
        struct Sink(Arc<Mutex<Vec<u8>>>);
        impl std::io::Write for Sink {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let text = Arc::new(Mutex::new(Vec::new()));
        let sink = text.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(move || Sink(sink.clone()))
            .with_ansi(false)
            .with_max_level(tracing::Level::INFO)
            .finish();
        Self {
            text,
            _guard: tracing::subscriber::set_default(subscriber),
        }
    }

    fn text(&self) -> String {
        String::from_utf8_lossy(&self.text.lock().unwrap()).into_owned()
    }
}

/// A host with no engine socket (no container engine) says so once, at info, and is looked at again
/// like any other host; a socket that is there and does not answer, or that this process may not
/// open, is a warning.
#[tokio::test(start_paused = true)]
async fn a_host_with_no_engine_says_so_once_and_without_a_warning() {
    for (why, warned) in [
        (NotWatched::Absent, false),
        (NotWatched::Silent, true),
        (NotWatched::Denied, true),
    ] {
        let logged = Logged::capture();
        let outbox = Arc::new(Outbox::new());
        let cancel = CancellationToken::new();
        let host = Host::new(vec![Err(why.clone())]);
        let task = tokio::spawn(follow(host.clone(), outbox.clone(), cancel.clone()));
        tokio::time::sleep(Duration::from_secs(200)).await;
        cancel.cancel();
        task.await.unwrap();
        let text = logged.text();
        assert_eq!(text.contains(" WARN "), warned, "{why}: {text}");
        assert_eq!(
            text.matches("discovery:").count(),
            1,
            "{why}: said once: {text}"
        );
        assert_eq!(
            host.opened(),
            11,
            "{why}: looked at again at 0, 1, 3, 7, 15 s, then every 30 s"
        );
    }
}

/// A feed that keeps ending at once is opened again for ever, never sooner than the waits allow
/// (1, 2, 4, 8, 16 s, then [`LONGEST_REOPEN`]): an hour of it is about two opens a minute, each
/// saying one change, the first too, and the agent never stops watching.
#[tokio::test(start_paused = true)]
async fn a_feed_that_keeps_ending_is_opened_again_every_longest_reopen() {
    let outbox = Arc::new(Outbox::new());
    let sent = link_up(&outbox);
    let cancel = CancellationToken::new();
    let host = Host::new(vec![Ok((Vec::new(), true))]);
    let start = Instant::now();
    let task = tokio::spawn(follow(host.clone(), outbox.clone(), cancel.clone()));
    tokio::time::sleep(Duration::from_hours(1)).await;
    assert!(!task.is_finished(), "still watching after an hour");
    let attempts = host.attempts(start);
    let gaps: Vec<Duration> = attempts
        .windows(2)
        .map(|w| w[1].saturating_sub(w[0]))
        .collect();
    assert_eq!(
        gaps[..6],
        [1, 2, 4, 8, 16, 30].map(Duration::from_secs),
        "the waits double up to LONGEST_REOPEN"
    );
    assert!(
        gaps[5..].iter().all(|gap| *gap == LONGEST_REOPEN),
        "then every LONGEST_REOPEN: {gaps:?}"
    );
    // 0, 1, 3, 7, 15 s, then every 30 s from 31 s to the hour.
    assert_eq!(attempts.len(), 5 + 119);
    assert_eq!(
        sent.load(Ordering::SeqCst),
        attempts.len(),
        "one change per open"
    );
    cancel.cancel();
    task.await.unwrap();
}

/// A feed that stayed open for [`STEADY`] before it ended is opened again [`FIRST_REOPEN`] later,
/// however often that happened before: an engine restarted once a day is never kept waiting.
#[tokio::test(start_paused = true)]
async fn a_steady_feed_that_ends_starts_its_attempts_again() {
    let outbox = Arc::new(Outbox::new());
    let sent = link_up(&outbox);
    let cancel = CancellationToken::new();
    // Each feed says one change after STEADY, then ends: never a failed attempt.
    let host = Host::new(vec![Ok((vec![STEADY], true))]);
    let start = Instant::now();
    let task = tokio::spawn(follow(host.clone(), outbox.clone(), cancel.clone()));
    let opens = 15;
    tokio::time::sleep((STEADY + FIRST_REOPEN) * opens + STEADY / 2).await;
    let attempts = host.attempts(start);
    assert_eq!(
        attempts,
        (0..=opens)
            .map(|n| (STEADY + FIRST_REOPEN) * n)
            .collect::<Vec<_>>(),
        "opened again FIRST_REOPEN after each end"
    );
    assert_eq!(
        sent.load(Ordering::SeqCst),
        2 * usize::try_from(opens).unwrap() + 1,
        "each feed's change, and one for each open"
    );
    cancel.cancel();
    task.await.unwrap();
}

/// While the link is down, one `inventory.changed` waits in the outbox however many bursts there
/// are, so the lane is left to command results and other events. Once it is sent, the next burst is
/// queued again.
#[tokio::test(start_paused = true)]
async fn while_the_link_is_down_one_change_waits() {
    let outbox = Arc::new(Outbox::new());
    let cancel = CancellationToken::new();
    // A burst every 10 s.
    let host = Host::new(vec![Ok((
        storm(Duration::from_secs(10), 30, Duration::from_secs(10)),
        false,
    ))]);
    let task = tokio::spawn(follow(host.clone(), outbox.clone(), cancel.clone()));
    tokio::time::sleep(Duration::from_secs(105)).await;
    let frames = waiting(&outbox).await;
    assert_eq!(frames.len(), 1, "ten bursts, one change waiting");
    // The link comes back and its writer takes it: the next burst is queued.
    outbox.taken(&frames);
    tokio::time::sleep(Duration::from_secs(20)).await;
    assert_eq!(waiting(&outbox).await.len(), 1, "the next burst, once");
    cancel.cancel();
    task.await.unwrap();
}
