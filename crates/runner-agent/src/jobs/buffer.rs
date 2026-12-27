//! The job reports' buffer (spec 040 / H19 decision 8): every report the scheduler makes waits
//! here, in the agent's state directory ([`FILE`], one JSON line per report), until a link session
//! has sent it. It holds at most [`MAX_REPORTS`] reports for at most [`MAX_AGE`]; past either the
//! oldest go, counted.
//!
//! Delivery ([`ReportBuffer::deliver`]) hands the oldest reports to the link's control lane, at
//! most [`IN_FLIGHT`] at a time, so the lane is never full of them and a long outage waits here,
//! on disk. A report leaves the buffer when the writer has sent it ([`ReportBuffer::sent`], told
//! by [`crate::link::Outbox::on_sent`]). The lane keeps its order, so a report handed before one
//! that was sent, and not sent itself, was lost on the way (a send the link gave up on): it is
//! handed again. So is one handed at least [`LOST_AFTER`] ago when the link's outbox holds
//! nothing (the writer was cut off holding it, or the outbox let it go when full): nothing sent
//! after it would tell. A report can still reach One twice (sent, then the agent stopped before
//! it wrote that down, or handed again while a slow send still held it); One keeps one row per
//! run key and state.
//!
//! A report holds no variable's value (A-H19-14): the scheduler never puts one in.

use std::collections::VecDeque;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use ever_one_node_proto::frame::Event;
use ever_one_node_proto::job::JobReport;
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use tokio::sync::Notify;

use super::ms;

/// The buffer's file in the agent's state directory.
pub(crate) const FILE: &str = "job-reports.jsonl";
/// The most reports it holds.
pub(crate) const MAX_REPORTS: usize = 1_000;
/// The longest a report waits.
pub(crate) const MAX_AGE: Duration = Duration::from_hours(7 * 24);
/// The most reports handed to the link and not yet sent.
pub(crate) const IN_FLIGHT: usize = 32;
/// A report handed this long ago and not sent, while the link's outbox holds nothing, was lost.
pub(crate) const LOST_AFTER: Duration = Duration::from_secs(30);

/// One line of the file.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Line {
    /// When the report was made (milliseconds since the Unix epoch).
    at_ms: i64,
    report: JobReport,
}

/// A report's hand-off to the link.
#[derive(Debug, Clone, Copy)]
struct Hand {
    /// The order it was handed in.
    order: u64,
    /// When (milliseconds since the Unix epoch).
    at_ms: i64,
}

#[derive(Debug)]
struct Entry {
    line: Line,
    /// Handed to the link and not sent yet.
    handed: Option<Hand>,
}

impl Entry {
    fn is(&self, run_key: &str, state: &str) -> bool {
        self.line.report.run_key == run_key && self.line.report.state == state
    }
}

#[derive(Debug, Default)]
struct Inner {
    entries: VecDeque<Entry>,
    /// The order the next hand-off gets.
    next_hand: u64,
    /// Reports that went unsent (too many, or too old) since the agent started.
    dropped: u64,
    /// The file holds lines no longer in `entries`: it is written anew.
    stale: bool,
}

/// The job reports waiting to be sent.
#[derive(Debug)]
pub struct ReportBuffer {
    /// The file (none: the buffer lives in memory only).
    path: Option<PathBuf>,
    inner: Mutex<Inner>,
    /// A report came: deliver now.
    pub(crate) wake: Notify,
}

impl ReportBuffer {
    /// The buffer in `dir` (in memory only when `None`), with what it held when the agent
    /// stopped: the lines it can read, at most [`MAX_REPORTS`], none older than [`MAX_AGE`].
    #[must_use]
    pub fn open(dir: Option<&Path>, now: OffsetDateTime) -> Self {
        let path = dir.map(|d| d.join(FILE));
        let mut inner = Inner::default();
        if let Some(text) = path.as_ref().and_then(|p| std::fs::read_to_string(p).ok()) {
            for raw in text.lines().filter(|l| !l.trim().is_empty()) {
                if let Ok(line) = serde_json::from_str::<Line>(raw) {
                    let (run_key, state) = (&line.report.run_key, &line.report.state);
                    if !inner.entries.iter().any(|e| e.is(run_key, state)) {
                        inner.entries.push_back(Entry { line, handed: None });
                    }
                } else {
                    inner.stale = true;
                }
            }
        }
        inner.trim(now);
        let buffer = Self {
            path,
            inner: Mutex::new(inner),
            wake: Notify::new(),
        };
        buffer.compact(&mut buffer.inner());
        buffer
    }

    fn inner(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Keeps `report` until it is sent (a report it holds already, by run key and state, is kept
    /// once).
    pub fn push(&self, report: JobReport, now: OffsetDateTime) {
        {
            let mut inner = self.inner();
            if inner
                .entries
                .iter()
                .any(|e| e.is(&report.run_key, &report.state))
            {
                return;
            }
            let line = Line {
                at_ms: ms(now),
                report,
            };
            self.append(&line);
            inner.entries.push_back(Entry { line, handed: None });
            inner.trim(now);
            self.compact(&mut inner);
        }
        self.wake.notify_one();
    }

    /// Hands the oldest reports not handed yet to `send` (the link's control lane), while fewer
    /// than [`IN_FLIGHT`] wait there and `send` takes them. With `outbox_idle` (the link's outbox
    /// holds nothing to send), a report handed at least [`LOST_AFTER`] ago and not sent was lost
    /// on the way and is handed again. Answers how many it handed.
    pub fn deliver(
        &self,
        now: OffsetDateTime,
        outbox_idle: bool,
        send: impl Fn(Event) -> bool,
    ) -> usize {
        let mut inner = self.inner();
        inner.trim(now);
        self.compact(&mut inner);
        let now_ms = ms(now);
        if outbox_idle {
            let lost =
                now_ms.saturating_sub(i64::try_from(LOST_AFTER.as_millis()).unwrap_or(i64::MAX));
            for entry in &mut inner.entries {
                if entry.handed.is_some_and(|h| h.at_ms <= lost) {
                    entry.handed = None;
                }
            }
        }
        let mut in_flight = inner.entries.iter().filter(|e| e.handed.is_some()).count();
        let mut handed = 0;
        let mut next = inner.next_hand;
        for entry in &mut inner.entries {
            if in_flight >= IN_FLIGHT {
                break;
            }
            if entry.handed.is_some() {
                continue;
            }
            let report = &entry.line.report;
            let event = Event {
                kind: report.kind().to_owned(),
                at_ms: u64::try_from(entry.line.at_ms).unwrap_or_default(),
                task: None,
                data: serde_json::to_value(report).unwrap_or_default(),
            };
            if !send(event) {
                break;
            }
            entry.handed = Some(Hand {
                order: next,
                at_ms: now_ms,
            });
            next += 1;
            in_flight += 1;
            handed += 1;
        }
        inner.next_hand = next;
        handed
    }

    /// The link sent `event`: a report it carried leaves the buffer, and one handed before it
    /// that was not sent is handed again.
    pub fn sent(&self, event: &Event) {
        if !event.kind.starts_with("job.run.") {
            return;
        }
        let field = |name: &str| event.data.get(name).and_then(|v| v.as_str());
        let (Some(run_key), Some(state)) = (field("run_key"), field("state")) else {
            return;
        };
        let mut inner = self.inner();
        let Some(at) = inner.entries.iter().position(|e| e.is(run_key, state)) else {
            return;
        };
        let order = inner.entries[at].handed.map(|h| h.order);
        inner.entries.remove(at);
        inner.stale = true;
        if let Some(order) = order {
            for entry in &mut inner.entries {
                if entry.handed.is_some_and(|h| h.order < order) {
                    entry.handed = None;
                }
            }
        }
        // The file is written anew by the next delivery, not on the writer.
        drop(inner);
        self.wake.notify_one();
    }

    /// How many reports wait.
    #[must_use]
    pub fn len(&self) -> usize {
        self.inner().entries.len()
    }

    /// Whether none waits.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Reports that went unsent (too many, or too old) since the agent started.
    #[must_use]
    pub fn dropped(&self) -> u64 {
        self.inner().dropped
    }

    fn append(&self, line: &Line) {
        let Some(path) = &self.path else { return };
        let Ok(mut text) = serde_json::to_string(line) else {
            return;
        };
        text.push('\n');
        let written = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .and_then(|mut f| f.write_all(text.as_bytes()));
        if let Err(e) = written {
            tracing::warn!(error = %e, "jobs: a report could not be written to the buffer's file");
        }
    }

    /// Writes the file anew when it holds lines the buffer no longer does.
    fn compact(&self, inner: &mut Inner) {
        if !inner.stale {
            return;
        }
        let Some(path) = &self.path else {
            inner.stale = false;
            return;
        };
        let mut text = String::new();
        for entry in &inner.entries {
            if let Ok(line) = serde_json::to_string(&entry.line) {
                text.push_str(&line);
                text.push('\n');
            }
        }
        let tmp = path.with_extension("jsonl.tmp");
        match std::fs::write(&tmp, text).and_then(|()| std::fs::rename(&tmp, path)) {
            Ok(()) => inner.stale = false,
            Err(e) => tracing::warn!(error = %e, "jobs: the buffer's file could not be written"),
        }
    }
}

impl Inner {
    /// Drops what is too old, then the oldest past [`MAX_REPORTS`].
    fn trim(&mut self, now: OffsetDateTime) {
        let oldest = ms(now).saturating_sub(i64::try_from(MAX_AGE.as_millis()).unwrap_or(i64::MAX));
        let before = self.entries.len();
        self.entries.retain(|e| e.line.at_ms >= oldest);
        while self.entries.len() > MAX_REPORTS {
            self.entries.pop_front();
        }
        let gone = before - self.entries.len();
        if gone > 0 {
            self.dropped += u64::try_from(gone).unwrap_or(u64::MAX);
            self.stale = true;
            tracing::warn!(
                gone,
                "jobs: reports waited too long or were too many and were left out"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Mutex, PoisonError};

    use ever_one_node_proto::frame::Event;
    use ever_one_node_proto::job::JobReport;
    use time::macros::datetime;

    use super::{FILE, IN_FLIGHT, LOST_AFTER, MAX_REPORTS, ReportBuffer};

    fn report(n: usize, state: &str) -> JobReport {
        JobReport {
            job: "env_1/res_1/report".into(),
            workspace: "ws_1".into(),
            resource: "res_1".into(),
            run_key: format!("job:env_1/res_1/report:{n}:1"),
            occurrence_ms: 0,
            attempt: 1,
            release: String::new(),
            state: state.into(),
            exit_code: None,
            reason: None,
            started_at_ms: None,
            ended_at_ms: None,
            tail: None,
            error: None,
        }
    }

    fn dir(name: &str) -> std::path::PathBuf {
        let d =
            std::env::temp_dir().join(format!("ever-one-job-buffer-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap_or_else(|e| panic!("{e}"));
        d
    }

    const NOW: time::OffsetDateTime = datetime!(2026-11-29 10:00:00 UTC);

    #[test]
    fn what_waits_outlives_the_agent_and_each_report_is_kept_once() {
        let d = dir("reopen");
        let b = ReportBuffer::open(Some(&d), NOW);
        b.push(report(1, "running"), NOW);
        b.push(report(1, "running"), NOW);
        b.push(report(1, "succeeded"), NOW);
        assert_eq!(b.len(), 2);
        drop(b);
        // A torn last line (the agent stopped while it wrote) is passed over.
        let mut text = std::fs::read_to_string(d.join(FILE)).unwrap_or_default();
        text.push_str("{\"at_ms\":1,\"rep");
        std::fs::write(d.join(FILE), text).unwrap_or_else(|e| panic!("{e}"));
        let b = ReportBuffer::open(Some(&d), NOW);
        assert_eq!(b.len(), 2);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn too_many_or_too_old_go_oldest_first_and_are_counted() {
        let d = dir("trim");
        let b = ReportBuffer::open(Some(&d), NOW);
        for n in 0..MAX_REPORTS + 5 {
            b.push(report(n, "running"), NOW);
        }
        assert_eq!((b.len(), b.dropped()), (MAX_REPORTS, 5));
        drop(b);
        let b = ReportBuffer::open(Some(&d), NOW);
        assert_eq!(b.len(), MAX_REPORTS);
        let first = std::fs::read_to_string(d.join(FILE)).unwrap_or_default();
        assert!(
            first.lines().next().is_some_and(|l| l.contains(":5:1\"")),
            "{}",
            &first[..200]
        );
        // Eight days on, none is left.
        let later = ReportBuffer::open(Some(&d), NOW + time::Duration::days(8));
        assert_eq!((later.len(), later.dropped()), (0, MAX_REPORTS as u64));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_report_leaves_once_sent_and_one_lost_on_the_way_is_handed_again() {
        let b = ReportBuffer::open(None, NOW);
        for n in 0..IN_FLIGHT + 3 {
            b.push(report(n, "running"), NOW);
        }
        let lane = Mutex::new(Vec::<Event>::new());
        let send = |e: Event| {
            lane.lock().unwrap_or_else(PoisonError::into_inner).push(e);
            true
        };
        // At most IN_FLIGHT wait in the lane; nothing more until some are sent.
        assert_eq!(b.deliver(NOW, false, send), IN_FLIGHT);
        assert_eq!(b.deliver(NOW, false, send), 0);
        let handed: Vec<Event> =
            std::mem::take(&mut *lane.lock().unwrap_or_else(PoisonError::into_inner));
        assert_eq!(handed[0].kind, "job.run.started");
        // The first is lost on the way, the second is sent: the first is handed again.
        b.sent(&handed[1]);
        assert_eq!(b.len(), IN_FLIGHT + 2);
        assert_eq!(
            b.deliver(NOW, false, send),
            2,
            "the lost one and the next one"
        );
        let again: Vec<String> = lane
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .map(|e| e.data["run_key"].as_str().unwrap_or_default().to_owned())
            .collect();
        assert_eq!(
            again[0],
            handed[0].data["run_key"].as_str().unwrap_or_default()
        );
        // A full lane takes nothing; it is tried again later.
        let b = ReportBuffer::open(None, NOW);
        b.push(report(1, "running"), NOW);
        assert_eq!(b.deliver(NOW, false, |_| false), 0);
        assert_eq!(b.deliver(NOW, false, |_| true), 1);
    }

    #[test]
    fn one_lost_with_nothing_sent_after_it_is_handed_again_once_the_link_holds_nothing() {
        let b = ReportBuffer::open(None, NOW);
        b.push(report(1, "running"), NOW);
        assert_eq!(b.deliver(NOW, true, |_| true), 1);
        // The writer was cut off holding it: no send after it tells.
        let soon = NOW + time::Duration::seconds(10);
        let later = NOW + LOST_AFTER + time::Duration::seconds(1);
        assert_eq!(
            b.deliver(soon, true, |_| true),
            0,
            "too soon to call it lost"
        );
        assert_eq!(
            b.deliver(later, false, |_| true),
            0,
            "the outbox may still hold it"
        );
        assert_eq!(b.deliver(later, true, |_| true), 1);
        assert_eq!(b.len(), 1);
    }
}
