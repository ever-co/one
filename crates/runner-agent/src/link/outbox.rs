//! What the agent has to send, in two bounded lanes (spec 025 decision 9).
//!
//! - **Control**: command results and events. Bounded; a sender waits when it is full, so a
//!   result is never dropped by the agent.
//! - **Bulk**: log and metric batches. Bounded; when it is full the **oldest** batch is dropped
//!   and counted, so a slow link costs old logs and never a command's result.
//!
//! The writer takes control frames first. Both lanes outlive a session: what was queued while the
//! link was down is sent when it comes back. Whoever must know that an event went out (the job
//! reports' buffer on disk, spec 040 / H19) is told through [`Outbox::on_sent`].

use std::collections::{HashSet, VecDeque};
use std::sync::{Mutex, PoisonError};

use ever_one_node_proto::Frame;
use ever_one_node_proto::frame::{
    Drops, Event, LogBatch, LogLine, MetricBatch, Sample, TrafficCount,
};
use tokio::sync::{Notify, mpsc};

/// Control frames waiting at most.
pub const CONTROL_CAPACITY: usize = 256;
/// Bulk batches waiting at most.
pub const BULK_CAPACITY: usize = 64;
/// Log lines in one batch at most.
pub const MAX_LINES: usize = 100;
/// Bytes of one log line at most; a longer line is cut.
pub const MAX_LINE_BYTES: usize = 8 * 1024;
/// Samples in one batch at most.
pub const MAX_SAMPLES: usize = 1000;

#[derive(Default)]
struct Bulk {
    queue: VecDeque<Frame>,
    log_seq: u64,
    metric_seq: u64,
    /// Dropped since the agent started.
    total: Drops,
    /// Dropped since the last batch of each kind was handed to the writer.
    since: Drops,
}

impl Bulk {
    fn count_drop(&mut self, frame: &Frame) {
        match frame {
            Frame::Logs(_) => {
                self.total.logs += 1;
                self.since.logs += 1;
            }
            Frame::Metrics(_) => {
                self.total.metrics += 1;
                self.since.metrics += 1;
            }
            _ => {}
        }
    }
}

/// Told of each event a session sent ([`Outbox::on_sent`]).
pub type SentHook = Box<dyn Fn(&Event) + Send + Sync>;

/// The agent's outgoing frames.
pub struct Outbox {
    control_tx: mpsc::Sender<Frame>,
    pub(crate) control_rx: tokio::sync::Mutex<mpsc::Receiver<Frame>>,
    bulk: Mutex<Bulk>,
    bulk_capacity: usize,
    ready: Notify,
    /// Control frames a session took and could not send: the next session sends them first.
    retry: Mutex<Vec<Frame>>,
    /// The kinds of the events queued by [`Outbox::event_once`] that the writer has not taken yet.
    once: Mutex<HashSet<String>>,
    /// Told of each event sent.
    sent_hooks: Mutex<Vec<SentHook>>,
}

impl std::fmt::Debug for Outbox {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Outbox")
            .field("dropped", &self.drops())
            .finish_non_exhaustive()
    }
}

impl Default for Outbox {
    fn default() -> Self {
        Self::with_capacity(CONTROL_CAPACITY, BULK_CAPACITY)
    }
}

/// Cuts `text` to at most `max` bytes on a character boundary.
fn cut(mut text: String, max: usize) -> String {
    if text.len() > max {
        let mut end = max;
        while end > 0 && !text.is_char_boundary(end) {
            end -= 1;
        }
        text.truncate(end);
    }
    text
}

impl Outbox {
    /// An outbox with the default bounds.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// An outbox with its own bounds (tests).
    #[must_use]
    pub fn with_capacity(control: usize, bulk: usize) -> Self {
        let (control_tx, control_rx) = mpsc::channel(control.max(1));
        Self {
            control_tx,
            control_rx: tokio::sync::Mutex::new(control_rx),
            bulk: Mutex::new(Bulk::default()),
            bulk_capacity: bulk.max(1),
            ready: Notify::new(),
            retry: Mutex::new(Vec::new()),
            once: Mutex::new(HashSet::new()),
            sent_hooks: Mutex::new(Vec::new()),
        }
    }

    fn bulk(&self) -> std::sync::MutexGuard<'_, Bulk> {
        self.bulk.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn push_bulk(&self, bulk: &mut Bulk, frame: Frame) {
        while bulk.queue.len() >= self.bulk_capacity {
            if let Some(oldest) = bulk.queue.pop_front() {
                bulk.count_drop(&oldest);
            }
        }
        bulk.queue.push_back(frame);
    }

    /// Queues log lines (in batches of at most [`MAX_LINES`]; a line over [`MAX_LINE_BYTES`] is
    /// cut). Never waits: when the lane is full the oldest batch is dropped and counted.
    pub fn logs(&self, lines: Vec<LogLine>) {
        if lines.is_empty() {
            return;
        }
        let mut lines: VecDeque<LogLine> = lines
            .into_iter()
            .map(|mut line| {
                line.text = cut(line.text, MAX_LINE_BYTES);
                line
            })
            .collect();
        {
            let mut bulk = self.bulk();
            while !lines.is_empty() {
                let take = lines.len().min(MAX_LINES);
                bulk.log_seq += 1;
                let batch = LogBatch {
                    seq: bulk.log_seq,
                    dropped: 0,
                    lines: lines.drain(..take).collect(),
                };
                self.push_bulk(&mut bulk, Frame::Logs(batch));
            }
        }
        self.ready.notify_one();
    }

    /// Queues samples (in batches of at most [`MAX_SAMPLES`]; a sample that is not a finite
    /// number is left out). Never waits.
    pub fn metrics(&self, samples: Vec<Sample>) {
        let mut samples: VecDeque<Sample> = samples
            .into_iter()
            .filter(|s| s.value.is_finite())
            .collect();
        if samples.is_empty() {
            return;
        }
        {
            let mut bulk = self.bulk();
            while !samples.is_empty() {
                let take = samples.len().min(MAX_SAMPLES);
                bulk.metric_seq += 1;
                let batch = MetricBatch {
                    seq: bulk.metric_seq,
                    dropped: 0,
                    samples: samples.drain(..take).collect(),
                    traffic: Vec::new(),
                };
                self.push_bulk(&mut bulk, Frame::Metrics(batch));
            }
        }
        self.ready.notify_one();
    }

    /// Queues finished minutes' top counts from the edge (spec 037 / H16 decision 21), in
    /// metric batches of at most [`MAX_SAMPLES`] counts. Never waits.
    pub fn traffic(&self, counts: Vec<TrafficCount>) {
        let mut counts: VecDeque<TrafficCount> = counts.into();
        if counts.is_empty() {
            return;
        }
        {
            let mut bulk = self.bulk();
            while !counts.is_empty() {
                let take = counts.len().min(MAX_SAMPLES);
                bulk.metric_seq += 1;
                let batch = MetricBatch {
                    seq: bulk.metric_seq,
                    dropped: 0,
                    samples: Vec::new(),
                    traffic: counts.drain(..take).collect(),
                };
                self.push_bulk(&mut bulk, Frame::Metrics(batch));
            }
        }
        self.ready.notify_one();
    }

    /// Queues an event. Returns `false` when the control lane is full and the event was left
    /// out (an event never delays a command's result).
    pub fn event(&self, event: Event) -> bool {
        self.control_tx.try_send(Frame::Event(event)).is_ok()
    }

    /// Queues an event unless one of its kind queued this way still waits in the lane: news that
    /// says the same each time ("something changed") waits once, however long the link is down,
    /// and leaves the lane to the rest. Returns `false` when the lane is full and it was left out.
    ///
    /// Once the writer takes it (`Outbox::taken`), the next one is queued, whatever becomes of that
    /// send: at most one is in flight and one waits, and news said while a send hangs is never lost
    /// with it.
    pub fn event_once(&self, event: Event) -> bool {
        let mut once = self.once.lock().unwrap_or_else(PoisonError::into_inner);
        if once.contains(&event.kind) {
            return true;
        }
        let kind = event.kind.clone();
        if self.control_tx.try_send(Frame::Event(event)).is_err() {
            return false;
        }
        once.insert(kind);
        true
    }

    /// The writer took `frames` out of the control lane: an event among them that
    /// [`Outbox::event_once`] queued may be queued again. Cleared at the take, not once the send
    /// went through, so a send that hangs, fails, is cut off or panics never holds the next one
    /// back.
    pub(crate) fn taken(&self, frames: &[Frame]) {
        let mut once = self.once.lock().unwrap_or_else(PoisonError::into_inner);
        if once.is_empty() {
            return;
        }
        for frame in frames {
            if let Frame::Event(event) = frame {
                once.remove(&event.kind);
            }
        }
    }

    /// Calls `hook` with each event a session has sent from now on: its send went through (the
    /// frame was written to the link, which is not yet One having kept it). A hook must be quick;
    /// it runs on the writer.
    pub fn on_sent(&self, hook: impl Fn(&Event) + Send + Sync + 'static) {
        self.sent_hooks
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(Box::new(hook));
    }

    /// Whether it holds nothing to send: the control lane and the frames a session gave back are
    /// empty (a writer may still hold what it took).
    pub(crate) fn is_idle(&self) -> bool {
        self.control_tx.capacity() == self.control_tx.max_capacity()
            && self
                .retry
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .is_empty()
    }

    /// The writer sent `frames`: the hooks hear of the events among them.
    pub(crate) fn sent(&self, frames: &[Frame]) {
        let hooks = self
            .sent_hooks
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if hooks.is_empty() {
            return;
        }
        for frame in frames {
            if let Frame::Event(event) = frame {
                for hook in hooks.iter() {
                    hook(event);
                }
            }
        }
    }

    /// Queues a control frame (a command's result), waiting while the lane is full.
    pub(crate) async fn control(&self, frame: Frame) {
        // The receiver lives as long as the outbox: a send can only fail when both are gone.
        let _ = self.control_tx.send(frame).await;
    }

    /// Batches dropped since the agent started.
    #[must_use]
    pub fn drops(&self) -> Drops {
        self.bulk().total
    }

    /// Batches waiting in the bulk lane.
    #[must_use]
    pub fn bulk_len(&self) -> usize {
        self.bulk().queue.len()
    }

    /// The next bulk batch, waiting until there is one. The batch carries how many of its kind
    /// were dropped since the last one handed out. Dropping the future takes nothing.
    pub(crate) async fn next_bulk(&self) -> Frame {
        loop {
            let notified = self.ready.notified();
            {
                let mut bulk = self.bulk();
                if let Some(mut frame) = bulk.queue.pop_front() {
                    match &mut frame {
                        Frame::Logs(batch) => {
                            batch.dropped = std::mem::take(&mut bulk.since.logs);
                        }
                        Frame::Metrics(batch) => {
                            batch.dropped = std::mem::take(&mut bulk.since.metrics);
                        }
                        _ => {}
                    }
                    if !bulk.queue.is_empty() {
                        // Another batch waits: wake the next call.
                        self.ready.notify_one();
                    }
                    return frame;
                }
            }
            notified.await;
        }
    }

    /// Keeps what a failed send held: control frames go first in the next session; bulk batches
    /// are counted as dropped; pings are forgotten.
    pub(crate) fn requeue(&self, frames: Vec<Frame>) {
        let mut keep = Vec::new();
        {
            let mut bulk = self.bulk();
            for frame in frames {
                match frame {
                    Frame::Logs(_) | Frame::Metrics(_) => bulk.count_drop(&frame),
                    Frame::Ping(_) | Frame::Bye(_) | Frame::Hello(_) => {}
                    other => keep.push(other),
                }
            }
        }
        if !keep.is_empty() {
            let mut retry = self.retry.lock().unwrap_or_else(PoisonError::into_inner);
            retry.extend(keep);
            // Bounded like the lane itself: the oldest unsent results go first. An event left out
            // here was taken, so the next one of its kind is queued already or may be.
            let over = retry.len().saturating_sub(CONTROL_CAPACITY);
            retry.drain(..over);
        }
    }

    /// What a previous session could not send.
    pub(crate) fn take_retry(&self) -> Vec<Frame> {
        std::mem::take(&mut *self.retry.lock().unwrap_or_else(PoisonError::into_inner))
    }
}

#[cfg(test)]
mod tests {
    use ever_one_node_proto::Frame;
    use ever_one_node_proto::frame::{LogLine, Sample, Stream};

    use super::{MAX_LINE_BYTES, MAX_LINES, Outbox, cut};

    fn line(text: &str) -> LogLine {
        LogLine {
            at_ms: 1,
            source: "c1".into(),
            stream: Stream::Stdout,
            text: text.to_owned(),
            workload: None,
        }
    }

    #[tokio::test]
    async fn a_full_bulk_lane_drops_the_oldest_batch_and_counts_it() {
        let outbox = Outbox::with_capacity(4, 3);
        for n in 0..5 {
            outbox.logs(vec![line(&format!("line {n}"))]);
        }
        // Batches 1 and 2 are gone; 3, 4 and 5 wait.
        assert_eq!(outbox.bulk_len(), 3);
        assert_eq!(outbox.drops().logs, 2);
        let Frame::Logs(first) = outbox.next_bulk().await else {
            panic!("a log batch");
        };
        assert_eq!((first.seq, first.dropped), (3, 2));
        assert_eq!(first.lines[0].text, "line 2");
        // The count is reported once: the next batch says nothing was dropped before it.
        let Frame::Logs(second) = outbox.next_bulk().await else {
            panic!("a log batch");
        };
        assert_eq!((second.seq, second.dropped), (4, 0));
        // Known-good control: below the bound nothing is dropped.
        let roomy = Outbox::with_capacity(4, 8);
        for n in 0..5 {
            roomy.logs(vec![line(&format!("line {n}"))]);
        }
        assert_eq!((roomy.bulk_len(), roomy.drops().logs), (5, 0));
    }

    #[tokio::test]
    async fn logs_and_metrics_are_counted_apart() {
        let outbox = Outbox::with_capacity(4, 2);
        let sample = |value: f64| Sample {
            at_ms: 1,
            name: "cpu_millis".into(),
            subject: String::new(),
            value,
            labels: std::collections::BTreeMap::new(),
            minute: None,
        };
        outbox.metrics(vec![sample(1.0)]);
        outbox.logs(vec![line("a")]);
        outbox.logs(vec![line("b")]); // drops the metric batch
        outbox.logs(vec![line("c")]); // drops log batch 1
        let drops = outbox.drops();
        assert_eq!((drops.logs, drops.metrics), (1, 1));
        // A sample that is not a number is never queued.
        let clean = Outbox::new();
        clean.metrics(vec![sample(f64::NAN)]);
        assert_eq!(clean.bulk_len(), 0);
    }

    #[tokio::test]
    async fn big_input_is_split_and_long_lines_are_cut() {
        let outbox = Outbox::new();
        outbox.logs((0..=MAX_LINES).map(|n| line(&n.to_string())).collect());
        assert_eq!(outbox.bulk_len(), 2);
        let long = "é".repeat(MAX_LINE_BYTES);
        outbox.logs(vec![line(&long)]);
        let _ = outbox.next_bulk().await;
        let _ = outbox.next_bulk().await;
        let Frame::Logs(batch) = outbox.next_bulk().await else {
            panic!("a log batch");
        };
        assert!(batch.lines[0].text.len() <= MAX_LINE_BYTES);
        assert!(batch.lines[0].text.chars().all(|c| c == 'é'));
        assert_eq!(cut("abc".into(), 10), "abc");
    }

    #[tokio::test]
    async fn an_event_never_waits_and_unsent_results_come_back_first() {
        let outbox = Outbox::with_capacity(1, 4);
        let event = || ever_one_node_proto::frame::Event {
            kind: "oom".into(),
            at_ms: 1,
            task: None,
            data: serde_json::Value::Null,
        };
        assert!(outbox.event(event()));
        assert!(!outbox.event(event()), "the lane is full: left out");
        // A failed send gives its frames back: the event is kept, the batch is counted.
        let taken = outbox.control_rx.lock().await.recv().await.unwrap();
        outbox.logs(vec![line("x")]);
        let batch = outbox.next_bulk().await;
        outbox.requeue(vec![taken.clone(), batch]);
        assert_eq!(outbox.take_retry(), vec![taken]);
        assert_eq!(outbox.drops().logs, 1);
        assert_eq!(outbox.take_retry(), [] as [ever_one_node_proto::Frame; 0]);
    }

    #[tokio::test]
    async fn the_hooks_hear_of_each_event_sent_and_of_nothing_else() {
        let outbox = Outbox::with_capacity(4, 4);
        let heard = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let h = heard.clone();
        outbox.on_sent(move |e| {
            h.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(e.kind.clone());
        });
        let event = |kind: &str| ever_one_node_proto::frame::Event {
            kind: kind.into(),
            at_ms: 1,
            task: None,
            data: serde_json::Value::Null,
        };
        assert!(outbox.is_idle());
        assert!(outbox.event(event("job.run.started")));
        assert!(!outbox.is_idle(), "the lane holds it");
        let taken = waiting(&outbox).await;
        assert!(outbox.is_idle(), "the writer holds it");
        // Taken is not sent: a send that fails gives the frames back, and no hook hears of them.
        outbox.requeue(taken);
        assert!(
            heard
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_empty()
        );
        assert!(!outbox.is_idle(), "given back");
        let mut frames = outbox.take_retry();
        frames.push(Frame::Ping(ever_one_node_proto::frame::Ping {
            seq: 1,
            at_ms: 0,
        }));
        outbox.sent(&frames);
        assert_eq!(
            *heard
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            ["job.run.started"]
        );
    }

    /// The control frames waiting in `outbox`, taken out.
    async fn waiting(outbox: &Outbox) -> Vec<Frame> {
        let mut rx = outbox.control_rx.lock().await;
        std::iter::from_fn(|| rx.try_recv().ok()).collect()
    }

    /// An event queued once waits once in the lane until the writer takes it, then the next one is
    /// queued, whatever becomes of that send; a full lane leaves it out and the next one is tried.
    #[tokio::test]
    async fn an_event_queued_once_waits_once_until_the_writer_takes_it() {
        let outbox = Outbox::with_capacity(2, 4);
        let event = |kind: &str| ever_one_node_proto::frame::Event {
            kind: kind.into(),
            at_ms: 1,
            task: None,
            data: serde_json::Value::Null,
        };
        for _ in 0..10 {
            assert!(outbox.event_once(event("changed")));
        }
        let taken = waiting(&outbox).await;
        assert_eq!(taken.len(), 1, "ten, one waiting");
        // Out of the lane but not taken by the writer: none more is queued.
        assert!(outbox.event_once(event("changed")));
        assert_eq!(
            waiting(&outbox).await,
            [] as [ever_one_node_proto::Frame; 0]
        );
        // The writer takes it: the next one is queued, once, while its send is in flight.
        outbox.taken(&taken);
        for _ in 0..10 {
            assert!(outbox.event_once(event("changed")));
        }
        let next = waiting(&outbox).await;
        assert_eq!(next.len(), 1, "one in flight, one waiting");
        // The send fails: the frame taken is kept for the next session, and holds nothing back.
        outbox.requeue(taken);
        assert_eq!(outbox.take_retry().len(), 1);
        // The retry list drops the oldest it cannot keep: dropped, it held nothing back either.
        outbox.taken(&next);
        outbox.requeue(next);
        outbox.requeue(
            (0..super::CONTROL_CAPACITY)
                .map(|_| Frame::Event(event("task.ended")))
                .collect(),
        );
        assert_eq!(outbox.take_retry().len(), super::CONTROL_CAPACITY);
        assert!(outbox.event_once(event("changed")));
        let taken = waiting(&outbox).await;
        assert_eq!(taken.len(), 1);
        outbox.taken(&taken);
        // A full lane leaves it out, and the next one is queued once there is room.
        assert!(outbox.event(event("oom")));
        assert!(outbox.event(event("oom")));
        assert!(!outbox.event_once(event("changed")), "the lane is full");
        let _ = waiting(&outbox).await;
        assert!(outbox.event_once(event("changed")));
        let taken = waiting(&outbox).await;
        assert_eq!(taken.len(), 1);
        outbox.taken(&taken);
        // Each kind waits apart.
        assert!(outbox.event_once(event("changed")));
        assert!(outbox.event_once(event("other")));
        assert!(outbox.event_once(event("changed")));
        assert_eq!(waiting(&outbox).await.len(), 2);
    }
}
