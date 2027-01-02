//! A place that changed is scanned again (spec 080): a server's agent saw its container
//! engine change, its source said so into the [`ever_one_discovery_api::Changes`] slot, and this
//! plugin listens there.
//!
//! - **At once, then once per window.** A place is scanned at once when its first change
//!   arrives, then at most once per window: the changes that arrive while it waits are one more
//!   scan, at the end of the wait. A storm of changes is at most one scan per window, and its last
//!   change is never left unscanned. The window is this process's: a server's changes arrive where
//!   its agent's link is held.
//! - **A place that keeps changing waits longer**. Its window starts at
//!   `change_interval_seconds` (default [`CHANGE_INTERVAL`]) and doubles with each scan of a
//!   change that came within two windows of its last scan, up to the scan period
//!   (`scan_period_minutes`; [`LONGEST_CHANGE_INTERVAL`] when scheduled scans are off). A place
//!   quiet for two windows starts again at `change_interval_seconds`. A container in a crash loop
//!   (a change a minute) costs its server 8 scans in the first hour and then 4 an hour, not 60;
//!   a change after a quiet window is still scanned at once.
//! - **And comes back down, after a gap longer than its window**.
//!   A change that comes after more than a full window with no change halves the window for
//!   each such window, down to `change_interval_seconds`. If the place's last scan is then more
//!   than two of those windows ago, the place starts again at `change_interval_seconds`;
//!   otherwise the doubling at its next scan puts the window back. So a place comes back down
//!   only after a gap longer than its window: one at the scan period whose job starts every
//!   20 minutes (and stops a minute later) has its changes scanned at once again, but one whose
//!   job starts every 16 minutes or more often keeps the scan period (open
//!   for the owner). A crash loop is never quiet for a window, and keeps its back-off.
//! - **A bound on all of them**. At most [`scans_at_once`] change scans run at once, all
//!   places together; the others wait for a turn. Each ends in an ingest transaction that holds
//!   a pooled connection while it waits for its place, so they keep to a third of the pool, as
//!   adoptions do.
//! - **A whole scan.** The scan reads every probe, `requested_by: "change"`. The engine's events
//!   name containers, networks and volumes, but a scan of the engine probe alone would not answer
//!   for them: the refiners (owners and routes in the roles family; stacks and label routes in
//!   the engine's) link a container to what other probes found, and an item's fingerprint covers
//!   its links and its role. Without those probes the containers would be stored as changed, and
//!   changed back at the next whole scan.
//! - **When it cannot scan now**. A scan of the place that runs, or an adoption of it under
//!   way, may have read the place before the change: the scan is tried again every
//!   [`RETRY_AFTER`] until the place is free, for at most [`ABANDONED_AFTER`] (by then a scan that
//!   runs counts as abandoned). A place that is offline or gone is left: its agent's next link
//!   and the schedule scan it.
//! - **Off.** With `scan_on_change: false` the plugin does not listen (the source then does not
//!   even look a change's place up), and the places keep their scheduled scans.

use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use ever_one_core::OneError;
use ever_one_discovery_api::{ChangeListener, PlaceChanged};
use tokio::sync::Semaphore;
use tokio::time::Instant;

use crate::Deps;
use crate::errors::{self, Reason};
use crate::scan::{self, ABANDONED_AFTER, Requester};

/// The window a place's change scans keep apart, by default (`change_interval_seconds`).
pub(crate) const CHANGE_INTERVAL: Duration = Duration::from_secs(30);

/// The longest window `change_interval_seconds` may set, and the longest a place that keeps
/// changing waits when scheduled scans are off.
pub(crate) const LONGEST_CHANGE_INTERVAL: Duration = Duration::from_hours(1);

/// How long a change scan that found the place busy waits before it tries again.
pub(crate) const RETRY_AFTER: Duration = Duration::from_secs(5);

/// The pooled connections the change scans may want at once, as a share of the pool: a third,
/// as adoptions ([`crate::adopt::CONNECTIONS_PER_ADOPTION`]).
const POOL_SHARE: u32 = 3;

/// How many change scans may run at once with a database pool of `pool` connections: a third of
/// it, at least one.
pub(crate) fn scans_at_once(pool: u32) -> usize {
    usize::try_from(pool / POOL_SHARE)
        .unwrap_or(usize::MAX)
        .max(1)
}

/// What a change scan is: [`Deps`]'s scan in the product, a stand-in in the tests.
pub(crate) trait Rescan: Clone + Send + Sync + 'static {
    /// Whether changes are scanned at all (`scan_on_change`).
    fn on(&self) -> bool;

    /// The window a place's change scans keep apart at first (`change_interval_seconds`).
    fn window(&self) -> Duration;

    /// The longest window of a place that keeps changing: the scan period, which scans it
    /// anyway.
    fn longest_window(&self) -> Duration;

    /// Scans `place` once, as asked for by a change.
    fn scan(&self, place: &PlaceChanged) -> impl Future<Output = Result<(), OneError>> + Send;
}

impl Rescan for Deps {
    fn on(&self) -> bool {
        self.settings.scan_on_change
    }

    fn window(&self) -> Duration {
        self.settings.change_interval()
    }

    fn longest_window(&self) -> Duration {
        match self.settings.scan_period_minutes {
            0 => LONGEST_CHANGE_INTERVAL,
            minutes => Duration::from_mins(u64::from(minutes)),
        }
    }

    async fn scan(&self, place: &PlaceChanged) -> Result<(), OneError> {
        scan::run(
            self,
            place.workspace,
            &Requester::Change,
            place.kind,
            &place.id,
        )
        .await
        .map(|_| ())
    }
}

/// How a place's change scans are paced.
#[derive(Debug, Clone, Copy)]
struct Pace {
    /// When its last change scan started; `None` before the first.
    last: Option<Instant>,
    /// How long it waits after a scan before the next.
    window: Duration,
    /// When its last change came.
    changed: Instant,
    /// A change came that no scan has started for yet.
    pending: bool,
    /// A task follows the place: it scans once the window allows.
    following: bool,
}

/// The listener: the places that changed lately, each with its pace, and the turns change scans
/// take.
#[derive(Clone)]
pub(crate) struct Rescans<R> {
    rescan: R,
    places: Arc<Mutex<HashMap<PlaceChanged, Pace>>>,
    turns: Arc<Semaphore>,
}

impl<R: Rescan> Rescans<R> {
    /// The listener, running at most `at_once` change scans at once ([`scans_at_once`]).
    pub(crate) fn new(rescan: R, at_once: usize) -> Self {
        Self {
            rescan,
            places: Arc::default(),
            turns: Arc::new(Semaphore::new(at_once.max(1))),
        }
    }

    fn places(&self) -> std::sync::MutexGuard<'_, HashMap<PlaceChanged, Pace>> {
        self.places.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Scans `place` once its window allows, and again while changes came during the scan.
    async fn follow(self, place: PlaceChanged) {
        loop {
            let wake = self
                .places()
                .get(&place)
                .and_then(|state| Some(state.last? + state.window));
            if let Some(wake) = wake {
                tokio::time::sleep_until(wake).await;
            }
            {
                let base = self.rescan.window();
                let longest = self.rescan.longest_window().max(base);
                let mut places = self.places();
                let Some(state) = places.get_mut(&place) else {
                    return;
                };
                let now = Instant::now();
                state.pending = false;
                state.window = match state.last {
                    // It changed again within two windows of its last scan: it keeps changing.
                    Some(last)
                        if now.saturating_duration_since(last)
                            <= state.window.saturating_mul(2) =>
                    {
                        state.window.saturating_mul(2).min(longest)
                    }
                    _ => base,
                };
                state.last = Some(now);
            }
            self.scan(&place).await;
            let mut places = self.places();
            let Some(state) = places.get_mut(&place) else {
                return;
            };
            if !state.pending {
                state.following = false;
                return;
            }
        }
    }

    /// One change scan of `place`, in its turn, tried again while the place is busy.
    async fn scan(&self, place: &PlaceChanged) {
        let until = Instant::now() + ABANDONED_AFTER;
        loop {
            let scanned = {
                let Ok(_turn) = self.turns.acquire().await else {
                    return;
                };
                self.rescan.scan(place).await
            };
            let Err(e) = scanned else {
                return;
            };
            if !matches!(
                errors::reason_of(&e),
                Some(Reason::ScanRunning | Reason::AdoptionUnderWay)
            ) {
                tracing::info!(kind = %place.kind, id = %place.id, error = %e,
                    "discovery: the scan after a change did not complete");
                return;
            }
            if Instant::now() + RETRY_AFTER > until {
                tracing::info!(kind = %place.kind, id = %place.id,
                    "discovery: the place stayed busy, so its change is seen at its next scan");
                return;
            }
            tokio::time::sleep(RETRY_AFTER).await;
        }
    }

    /// How many places a task follows now.
    #[cfg(test)]
    fn following(&self) -> usize {
        self.places()
            .values()
            .filter(|state| state.following)
            .count()
    }

    /// How many places are remembered.
    #[cfg(test)]
    fn remembered(&self) -> usize {
        self.places().len()
    }
}

impl<R: Rescan> ChangeListener for Rescans<R> {
    fn changed(&self, place: PlaceChanged) {
        if !self.rescan.on() {
            return;
        }
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            tracing::warn!("discovery: a change arrived outside the server's runtime and was left");
            return;
        };
        let now = Instant::now();
        let base = self.rescan.window();
        {
            let mut places = self.places();
            // A place quiet for two windows is forgotten: its next change starts afresh.
            places.retain(|_, state| {
                state.following
                    || state.last.is_some_and(|last| {
                        now.saturating_duration_since(last) <= state.window.saturating_mul(2)
                    })
            });
            let state = places.entry(place.clone()).or_insert(Pace {
                last: None,
                window: base,
                changed: now,
                pending: false,
                following: false,
            });
            // Each full window with no change halves the window, down to the base; the
            // doubling at the next scan undoes it unless the place's last scan is long past.
            let mut quiet = now.saturating_duration_since(state.changed);
            while quiet > state.window && state.window > base {
                quiet = quiet.saturating_sub(state.window);
                state.window = (state.window / 2).max(base);
            }
            state.changed = now;
            state.pending = true;
            if state.following {
                return;
            }
            state.following = true;
        }
        runtime.spawn(self.clone().follow(place));
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use ever_one_core::WorkspaceId;

    use super::*;

    /// Counts the scans, by place and when, and how many ran at once; each takes `takes` and
    /// answers as `busy` says.
    #[derive(Clone)]
    struct Counted {
        window: Duration,
        longest: Duration,
        on: bool,
        takes: Duration,
        busy: Arc<AtomicBool>,
        scans: Arc<Mutex<Vec<(String, Instant)>>>,
        running: Arc<AtomicUsize>,
        most: Arc<AtomicUsize>,
    }

    impl Counted {
        fn new(window: Duration) -> Self {
            Self {
                window,
                longest: Duration::from_mins(15),
                on: true,
                takes: Duration::ZERO,
                busy: Arc::default(),
                scans: Arc::default(),
                running: Arc::default(),
                most: Arc::default(),
            }
        }

        fn of(&self, id: &str) -> Vec<Instant> {
            self.scans
                .lock()
                .unwrap()
                .iter()
                .filter(|(of, _)| of == id)
                .map(|(_, at)| *at)
                .collect()
        }

        /// When `id` was scanned, from `start`.
        fn offsets(&self, id: &str, start: Instant) -> Vec<Duration> {
            self.of(id).iter().map(|at| *at - start).collect()
        }
    }

    impl Rescan for Counted {
        fn on(&self) -> bool {
            self.on
        }

        fn window(&self) -> Duration {
            self.window
        }

        fn longest_window(&self) -> Duration {
            self.longest
        }

        fn scan(&self, place: &PlaceChanged) -> impl Future<Output = Result<(), OneError>> + Send {
            self.scans
                .lock()
                .unwrap()
                .push((place.id.clone(), Instant::now()));
            let busy = self.busy.load(Ordering::SeqCst);
            let (takes, running, most) = (self.takes, self.running.clone(), self.most.clone());
            async move {
                let now = running.fetch_add(1, Ordering::SeqCst) + 1;
                most.fetch_max(now, Ordering::SeqCst);
                tokio::time::sleep(takes).await;
                running.fetch_sub(1, Ordering::SeqCst);
                if busy {
                    Err(errors::refuse(
                        Reason::ScanRunning,
                        "a scan of the place runs",
                    ))
                } else {
                    Ok(())
                }
            }
        }
    }

    fn place(workspace: WorkspaceId, id: &str) -> PlaceChanged {
        PlaceChanged {
            workspace,
            kind: "node",
            id: id.into(),
        }
    }

    /// The bound on the event stream: a storm of changes at one place (a thousand, 90 ms apart:
    /// a minute and a half of them) is scanned at once, then at the end of each window it changed
    /// in, each window twice the one before (30 s, then 60 s): the last change is scanned. Another
    /// place is its own. Once quiet, nothing follows the place, and it is forgotten after two
    /// windows.
    #[tokio::test(start_paused = true)]
    async fn a_storm_of_changes_is_one_scan_per_window() {
        let window = Duration::from_secs(30);
        let counted = Counted::new(window);
        let rescans = Rescans::new(counted.clone(), 6);
        let workspace = WorkspaceId::new();
        let start = Instant::now();
        rescans.changed(place(workspace, "tgt_other"));
        for _ in 0..1_000 {
            rescans.changed(place(workspace, "tgt_storm"));
            tokio::time::sleep(Duration::from_millis(90)).await;
        }
        tokio::time::sleep(window * 3).await;
        assert_eq!(
            counted.offsets("tgt_storm", start),
            [0, 30, 90].map(Duration::from_secs),
            "at once, then at the end of each window it changed in, twice as long each time"
        );
        assert_eq!(counted.of("tgt_other").len(), 1);
        assert_eq!(rescans.following(), 0, "nothing follows a quiet place");
        // The storm's place, scanned last at 90 s with a window of 120 s, is forgotten at 330 s.
        tokio::time::sleep(Duration::from_secs(160)).await;
        rescans.changed(place(workspace, "tgt_next"));
        assert_eq!(rescans.remembered(), 1, "only the place that just changed");
    }

    /// A change after the window is scanned at once; a change in it, at its end. A change within
    /// two windows of the last scan says the place keeps changing: its window doubles (the change
    /// at 41 s waits for 91 s, not 61 s as with a fixed window).
    #[tokio::test(start_paused = true)]
    async fn a_change_is_scanned_at_once_unless_its_place_was_in_its_window() {
        let window = Duration::from_secs(30);
        let counted = Counted::new(window);
        let rescans = Rescans::new(counted.clone(), 6);
        let workspace = WorkspaceId::new();
        let start = Instant::now();
        rescans.changed(place(workspace, "tgt_1"));
        tokio::time::sleep(Duration::from_secs(31)).await;
        rescans.changed(place(workspace, "tgt_1"));
        tokio::time::sleep(Duration::from_secs(10)).await;
        rescans.changed(place(workspace, "tgt_1"));
        tokio::time::sleep(window * 3).await;
        assert_eq!(
            counted.offsets("tgt_1", start),
            [0, 31, 91].map(Duration::from_secs)
        );
    }

    /// A place that keeps changing (a container in a crash loop: a change
    /// a minute for an hour) waits twice as long after each scan, up to the scan period: 8 scans
    /// in the hour, not 60. Quiet for two windows, it starts again: its next change is scanned at
    /// once, and the one after waits one first window.
    #[tokio::test(start_paused = true)]
    async fn a_place_that_keeps_changing_waits_longer_each_time() {
        let window = Duration::from_secs(30);
        let counted = Counted::new(window);
        let rescans = Rescans::new(counted.clone(), 6);
        let workspace = WorkspaceId::new();
        let start = Instant::now();
        for _ in 0..60 {
            rescans.changed(place(workspace, "tgt_loop"));
            tokio::time::sleep(Duration::from_mins(1)).await;
        }
        assert_eq!(
            counted.offsets("tgt_loop", start),
            [0, 60, 120, 240, 480, 960, 1_860, 2_760].map(Duration::from_secs),
            "the window doubles up to the scan period (15 min)"
        );
        // Quiet for two windows (30 min), the place starts again.
        tokio::time::sleep(Duration::from_mins(60)).await;
        let quiet = Instant::now();
        rescans.changed(place(workspace, "tgt_loop"));
        tokio::time::sleep(Duration::from_secs(10)).await;
        rescans.changed(place(workspace, "tgt_loop"));
        tokio::time::sleep(window * 3).await;
        let scans = counted.of("tgt_loop");
        assert_eq!(scans.len(), 8 + 1 + 2);
        assert_eq!(
            scans[8] - start,
            Duration::from_mins(61),
            "the loop's last change is scanned, at the end of its window"
        );
        assert_eq!(
            scans[9..].iter().map(|at| *at - quiet).collect::<Vec<_>>(),
            [0, 30].map(Duration::from_secs),
            "at once, then after the first window again"
        );
    }

    /// The window comes back down. An hour of a crash loop takes the
    /// place's window to the scan period (15 min); then a job started every 20 minutes, which
    /// stops a minute later (two changes a run), has each change scanned at once. Without the
    /// step down, each stop waited 14 minutes after its start's scan.
    #[tokio::test(start_paused = true)]
    async fn a_place_that_changes_now_and_then_after_a_loop_is_scanned_at_once_again() {
        let counted = Counted::new(Duration::from_secs(30));
        let rescans = Rescans::new(counted.clone(), 6);
        let workspace = WorkspaceId::new();
        let start = Instant::now();
        for _ in 0..60 {
            rescans.changed(place(workspace, "tgt_job"));
            tokio::time::sleep(Duration::from_mins(1)).await;
        }
        let mut changes = Vec::new();
        for run in 1..=3 {
            for after in [Duration::ZERO, Duration::from_mins(1)] {
                let at = start + Duration::from_mins(60 + 20 * run) + after;
                tokio::time::sleep_until(at).await;
                rescans.changed(place(workspace, "tgt_job"));
                changes.push(at - start);
            }
        }
        tokio::time::sleep(Duration::from_mins(30)).await;
        let scans = counted.offsets("tgt_job", start);
        assert_eq!(
            scans[..9],
            [0, 60, 120, 240, 480, 960, 1_860, 2_760, 3_660].map(Duration::from_secs),
            "the loop backs off to the scan period, and its last change is scanned"
        );
        assert_eq!(scans[9..], changes, "each change of the job, at once");
    }

    /// Change scans take turns, all places together. Sixty places that
    /// change at once (a fleet-wide upgrade), each scan taking 10 s, with six turns: never more
    /// than six at once, and each place scanned once, the last a minute and a half later.
    #[tokio::test(start_paused = true)]
    async fn change_scans_take_turns() {
        let mut counted = Counted::new(Duration::from_secs(30));
        counted.takes = Duration::from_secs(10);
        let rescans = Rescans::new(counted.clone(), 6);
        let workspace = WorkspaceId::new();
        let start = Instant::now();
        for n in 0..60 {
            rescans.changed(place(workspace, &format!("tgt_{n}")));
        }
        tokio::time::sleep(Duration::from_mins(5)).await;
        assert_eq!(counted.most.load(Ordering::SeqCst), 6, "six at most");
        let mut started: Vec<Duration> = counted
            .scans
            .lock()
            .unwrap()
            .iter()
            .map(|(_, at)| *at - start)
            .collect();
        assert_eq!(started.len(), 60, "each place once");
        started.sort();
        assert_eq!(started.last(), Some(&Duration::from_secs(90)));
        // The turns are a third of the database pool, at least one.
        assert_eq!(scans_at_once(20), 6);
        assert_eq!(scans_at_once(2), 1);
        // Known-good control: with a turn each, they all run at once.
        let mut all = Counted::new(Duration::from_secs(30));
        all.takes = Duration::from_secs(10);
        let rescans = Rescans::new(all.clone(), 60);
        for n in 0..60 {
            rescans.changed(place(workspace, &format!("tgt_{n}")));
        }
        tokio::time::sleep(Duration::from_mins(1)).await;
        assert_eq!(all.most.load(Ordering::SeqCst), 60);
    }

    /// A place a scan or an adoption holds is tried again every
    /// `RETRY_AFTER` until it is free, for at most `ABANDONED_AFTER` (when a scan that runs counts
    /// as abandoned), then left to its next scan: never a loop.
    #[tokio::test(start_paused = true)]
    async fn a_busy_place_is_tried_again_until_a_scan_would_be_abandoned() {
        let counted = Counted::new(Duration::from_secs(30));
        counted.busy.store(true, Ordering::SeqCst);
        let rescans = Rescans::new(counted.clone(), 6);
        let start = Instant::now();
        rescans.changed(place(WorkspaceId::new(), "tgt_1"));
        tokio::time::sleep(Duration::from_mins(10)).await;
        let expected: Vec<Duration> = (0..=60).map(|n| RETRY_AFTER * n).collect();
        assert_eq!(counted.offsets("tgt_1", start), expected);
        assert_eq!(expected.last(), Some(&ABANDONED_AFTER));
        assert_eq!(rescans.following(), 0);
        // Known-good control: a place that becomes free is scanned, and not tried again.
        counted.busy.store(false, Ordering::SeqCst);
        rescans.changed(place(WorkspaceId::new(), "tgt_2"));
        tokio::time::sleep(Duration::from_mins(1)).await;
        assert_eq!(counted.of("tgt_2").len(), 1);
    }

    /// `scan_on_change: false`: no change is heard.
    #[tokio::test(start_paused = true)]
    async fn off_no_change_is_scanned() {
        let mut counted = Counted::new(Duration::from_secs(30));
        counted.on = false;
        let rescans = Rescans::new(counted.clone(), 6);
        rescans.changed(place(WorkspaceId::new(), "tgt_1"));
        tokio::time::sleep(Duration::from_mins(1)).await;
        assert_eq!(counted.of("tgt_1"), [] as [tokio::time::Instant; 0]);
    }
}
