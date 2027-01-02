//! The work diary (IA §9.4; spec 016 decision 14): one record per (instance, UTC hour), counts only
//! — no message bodies, no file paths (extensions), commit subjects redacted — upserted with a
//! growing `revision` at every task transition, every 5 minutes and, `final`, at the end of the
//! hour. `operator_notes` is always `[]` (the server fills it); `tokens_internal` comes from the
//! relay. The `summary` is deterministic in v0 (the `cheap`-class summary is the agent runtime
//! v1's, spec 016 decision 30).

use std::collections::BTreeMap;

use ever_one_instance_proto::link::{
    DiaryActions, DiaryCommit, DiaryMessages, DiaryRecord, DiaryTask, FilesTouched, TaskSource,
    TokenUsage, UsageSample,
};
use ever_one_instance_proto::routes::InstanceState;
use time::OffsetDateTime;

use crate::redact::redact;

/// The start of `t`'s UTC hour.
#[must_use]
pub fn hour_start(t: OffsetDateTime) -> OffsetDateTime {
    let t = t.to_offset(time::UtcOffset::UTC);
    t.replace_minute(0)
        .and_then(|t| t.replace_second(0))
        .and_then(|t| t.replace_nanosecond(0))
        .unwrap_or(t)
}

/// The hour key (`2026-10-23T10:00:00Z`).
#[must_use]
pub fn hour_key(t: OffsetDateTime) -> String {
    hour_start(t)
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_default()
}

fn secs(d: time::Duration) -> u32 {
    u32::try_from(d.whole_seconds().max(0)).unwrap_or(u32::MAX)
}

/// The diary of the current hour.
#[derive(Debug, Clone)]
pub struct Diary {
    record: DiaryRecord,
    state: InstanceState,
    since: OffsetDateTime,
    working_tasks: BTreeMap<String, OffsetDateTime>,
}

impl Diary {
    /// A fresh record for the hour of `now`.
    #[must_use]
    pub fn new(
        instance_id: &str,
        release: &str,
        now: OffsetDateTime,
        state: InstanceState,
    ) -> Self {
        Self {
            record: DiaryRecord {
                diary_id: format!("dia_{}", ulid::Ulid::new()),
                instance_id: instance_id.to_owned(),
                hour_start: hour_start(now),
                revision: 0,
                is_final: false,
                release: release.to_owned(),
                working_seconds: 0,
                waiting_seconds: 0,
                tasks: Vec::new(),
                commits: Vec::new(),
                prs: Vec::new(),
                actions: DiaryActions::default(),
                messages: DiaryMessages::default(),
                files_touched: FilesTouched::default(),
                summary: String::new(),
                operator_notes: Vec::new(),
                screenshots: Vec::new(),
                tokens_internal: Vec::new(),
            },
            state,
            since: now,
            working_tasks: BTreeMap::new(),
        }
    }

    /// Continues a stored record of the same hour (after a restart).
    #[must_use]
    pub fn resume(record: DiaryRecord, now: OffsetDateTime, state: InstanceState) -> Self {
        Self {
            record,
            state,
            since: now,
            working_tasks: BTreeMap::new(),
        }
    }

    /// The hour this record covers.
    #[must_use]
    pub const fn hour(&self) -> OffsetDateTime {
        self.record.hour_start
    }

    /// The release label.
    pub fn set_release(&mut self, release: &str) {
        release.clone_into(&mut self.record.release);
    }

    fn accrue(&mut self, now: OffsetDateTime) {
        let end = now.min(self.record.hour_start + time::Duration::HOUR);
        let from = self.since.max(self.record.hour_start);
        if end > from {
            let s = secs(end - from);
            match self.state {
                InstanceState::Working => self.record.working_seconds += s,
                InstanceState::Waiting => self.record.waiting_seconds += s,
                _ => {}
            }
            for (task_id, started) in &mut self.working_tasks {
                let start = (*started).max(self.record.hour_start);
                if end > start
                    && let Some(t) = self.record.tasks.iter_mut().find(|t| &t.task_id == task_id)
                {
                    t.working_seconds += secs(end - start);
                }
                *started = end;
            }
        }
        self.since = now;
    }

    /// The instance's activity changed.
    pub fn on_state(&mut self, now: OffsetDateTime, state: InstanceState) {
        self.accrue(now);
        self.state = state;
    }

    /// A task changed state (`title` and `source` as assigned).
    pub fn on_task(
        &mut self,
        now: OffsetDateTime,
        task_id: &str,
        title: &str,
        source: &TaskSource,
        state: &str,
    ) {
        self.accrue(now);
        match self.record.tasks.iter_mut().find(|t| t.task_id == task_id) {
            Some(t) => state.clone_into(&mut t.state_at_end),
            None => self.record.tasks.push(DiaryTask {
                task_id: task_id.to_owned(),
                title: redact(title),
                source: source.clone(),
                state_at_end: state.to_owned(),
                working_seconds: 0,
            }),
        }
        if state == "working" {
            self.working_tasks.entry(task_id.to_owned()).or_insert(now);
        } else {
            self.working_tasks.remove(task_id);
        }
    }

    /// A commit (subject redacted).
    pub fn on_commit(&mut self, repo: &str, branch: &str, sha: &str, subject: &str) {
        self.record.commits.push(DiaryCommit {
            repo: repo.to_owned(),
            branch: branch.to_owned(),
            sha: sha.chars().take(12).collect(),
            subject: redact(subject),
            files_changed: 0,
            insertions: 0,
            deletions: 0,
        });
    }

    /// A file changed: only its extension is kept.
    pub fn on_file(&mut self, path: &std::path::Path) {
        let ext = path
            .extension()
            .map_or_else(|| "none".to_owned(), |e| e.to_string_lossy().to_lowercase());
        self.record.files_touched.count += 1;
        *self.record.files_touched.by_ext.entry(ext).or_default() += 1;
    }

    /// An action: `executed`, `queued` or `refused`.
    pub fn on_action(&mut self, kind: &str, decision: &str) {
        let a = &mut self.record.actions;
        match decision {
            "executed" => a.executed += 1,
            "queued" => a.queued += 1,
            _ => a.refused += 1,
        }
        *a.by_kind.entry(kind.to_owned()).or_default() += 1;
    }

    /// A message in or out on `channel`.
    pub fn on_message(&mut self, channel: &str, inbound: bool) {
        let m = &mut self.record.messages;
        let c = m.by_channel.entry(channel.to_owned()).or_default();
        if inbound {
            m.received += 1;
            c.received += 1;
        } else {
            m.out += 1;
            c.out += 1;
        }
    }

    /// Model usage from the relay.
    pub fn on_usage(&mut self, u: &UsageSample) {
        if !self
            .record
            .tokens_internal
            .iter()
            .any(|t| t.model == u.model)
        {
            self.record.tokens_internal.push(TokenUsage {
                model: u.model.clone(),
                input: 0,
                output: 0,
                cache_read: 0,
                cache_write: 0,
                cost_usd_micros: 0,
            });
        }
        let Some(t) = self
            .record
            .tokens_internal
            .iter_mut()
            .find(|t| t.model == u.model)
        else {
            return;
        };
        t.input += u.input;
        t.output += u.output;
        t.cache_read += u.cache_read;
        t.cache_write += u.cache_write;
        t.cost_usd_micros += u.cost_usd_micros;
    }

    /// Whether `now` is past this record's hour.
    #[must_use]
    pub fn hour_over(&self, now: OffsetDateTime) -> bool {
        hour_start(now) > self.record.hour_start
    }

    /// The next revision: accrues to `now`, builds the summary, bumps `revision`.
    pub fn snapshot(&mut self, now: OffsetDateTime) -> DiaryRecord {
        self.accrue(now);
        self.record.revision += 1;
        self.record.summary = summary(&self.record);
        self.record.clone()
    }

    /// Closes the hour (`final`) and starts the next one with the same state and working tasks.
    pub fn roll(&mut self, now: OffsetDateTime) -> DiaryRecord {
        let end = self.record.hour_start + time::Duration::HOUR;
        self.accrue(end);
        self.record.revision += 1;
        self.record.is_final = true;
        self.record.summary = summary(&self.record);
        let closed = self.record.clone();
        let carried: Vec<DiaryTask> = self
            .record
            .tasks
            .iter()
            .filter(|t| !matches!(t.state_at_end.as_str(), "done" | "failed" | "cancelled"))
            .map(|t| DiaryTask {
                working_seconds: 0,
                ..t.clone()
            })
            .collect();
        let working = std::mem::take(&mut self.working_tasks);
        *self = Self::new(&closed.instance_id, &closed.release, now, self.state);
        self.since = hour_start(now).max(end.min(now));
        self.record.tasks = carried;
        self.working_tasks = working.into_keys().map(|k| (k, self.since)).collect();
        closed
    }
}

/// The deterministic v0 summary: counts and task titles only.
#[must_use]
pub fn summary(r: &DiaryRecord) -> String {
    let minutes = |s: u32| s.div_ceil(60);
    let mut parts = vec![format!(
        "{} min working, {} min waiting",
        minutes(r.working_seconds),
        minutes(r.waiting_seconds)
    )];
    if !r.tasks.is_empty() {
        let tasks: Vec<String> = r
            .tasks
            .iter()
            .map(|t| format!("\"{}\" ({})", t.title, t.state_at_end.replace('_', " ")))
            .collect();
        parts.push(format!("tasks: {}", tasks.join(", ")));
    }
    let a = &r.actions;
    if a.executed + a.queued + a.refused > 0 {
        parts.push(format!(
            "actions: {} executed, {} awaiting approval, {} refused",
            a.executed, a.queued, a.refused
        ));
    }
    if !r.commits.is_empty() {
        parts.push(format!("{} commit(s)", r.commits.len()));
    }
    if r.files_touched.count > 0 {
        parts.push(format!("{} file change(s)", r.files_touched.count));
    }
    format!("{}.", parts.join("; "))
}

#[cfg(test)]
mod tests {
    use ever_one_instance_proto::link::TaskSource;
    use ever_one_instance_proto::routes::InstanceState;
    use time::macros::datetime;

    use super::{Diary, hour_key};

    #[test]
    fn counts_split_at_the_hour_and_never_carry_paths_or_secrets() {
        let t0 = datetime!(2026-10-23 10:50:00 UTC);
        let mut d = Diary::new("i", "juno@1.0.0", t0, InstanceState::Ready);
        let src = TaskSource {
            kind: "linear".into(),
            reference: "ENG-1".into(),
            url: None,
            thread_id: None,
        };
        d.on_task(
            t0,
            "t1",
            "Fix login (token ghp_abcdefghijklmnopqrstuvwxyz0123456789)",
            &src,
            "working",
        );
        d.on_state(t0, InstanceState::Working);
        d.on_file(std::path::Path::new("src/secret-client-name/api.PHP"));
        d.on_action("pr.draft", "executed");
        d.on_message("slack", true);
        let snap = d.snapshot(datetime!(2026-10-23 10:55:00 UTC));
        assert_eq!((snap.revision, snap.working_seconds), (1, 300));
        assert_eq!(snap.files_touched.by_ext["php"], 1);
        assert!(
            !serde_json::to_string(&snap)
                .unwrap()
                .contains("secret-client-name")
        );
        assert!(
            snap.tasks[0].title.contains("[REDACTED]"),
            "{}",
            snap.tasks[0].title
        );
        assert_eq!(snap.operator_notes, Vec::<serde_json::Value>::new());
        let closed = d.roll(datetime!(2026-10-23 11:05:00 UTC));
        assert!(closed.is_final);
        assert_eq!(closed.working_seconds, 600, "up to the hour's end only");
        assert_eq!(closed.tasks[0].working_seconds, 600);
        let next = d.snapshot(datetime!(2026-10-23 11:05:00 UTC));
        assert_eq!(hour_key(next.hour_start), "2026-10-23T11:00:00Z");
        assert_eq!((next.revision, next.working_seconds), (1, 300));
        assert_eq!(next.tasks[0].working_seconds, 300);
        assert!(
            next.summary.starts_with("5 min working"),
            "{}",
            next.summary
        );
    }
}
