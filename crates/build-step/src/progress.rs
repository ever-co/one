//! `buildctl --progress rawjson` → the build's events (decision 22).
//!
//! Each line `buildctl` prints on its standard error is one `SolveStatus` as JSON: the steps
//! (vertexes) that changed, the progress of pulls and pushes (statuses), output of `RUN` steps
//! (logs, base64), and warnings. [`Progress`] reports each step once when it starts and once when
//! it ends (`cached`, `done` with its duration, or `failed`), cuts the steps' output into lines,
//! and keeps the first failure for the outcome. A line that is not JSON is `buildctl`'s own
//! message, reported as a standard-error line.

use std::collections::BTreeMap;

use base64::Engine as _;
use ever_one_build_api::node::cut;
use ever_one_build_api::{BuildEvent, FailureReason, LogStream, StepStatus};
use serde::Deserialize;
use time::OffsetDateTime;

/// The most bytes of a step's output kept while its line has not ended.
const PARTIAL_MAX: usize = 64 * 1024;

#[derive(Debug, Default, Deserialize)]
struct SolveStatus {
    #[serde(default)]
    vertexes: Vec<Vertex>,
    #[serde(default)]
    statuses: Vec<Status>,
    #[serde(default)]
    logs: Vec<Log>,
    #[serde(default)]
    warnings: Vec<Warning>,
}

#[derive(Debug, Deserialize)]
struct Vertex {
    #[serde(default)]
    digest: String,
    #[serde(default)]
    name: String,
    #[serde(default, with = "time::serde::rfc3339::option")]
    started: Option<OffsetDateTime>,
    #[serde(default, with = "time::serde::rfc3339::option")]
    completed: Option<OffsetDateTime>,
    #[serde(default)]
    cached: bool,
    #[serde(default)]
    error: String,
}

#[derive(Debug, Deserialize)]
struct Status {
    #[serde(default)]
    id: String,
    #[serde(default)]
    total: i64,
    #[serde(default)]
    current: i64,
    #[serde(default, with = "time::serde::rfc3339::option")]
    completed: Option<OffsetDateTime>,
}

#[derive(Debug, Deserialize)]
struct Log {
    #[serde(default)]
    vertex: String,
    #[serde(default)]
    stream: i64,
    #[serde(default)]
    data: String,
}

#[derive(Debug, Deserialize)]
struct Warning {
    #[serde(default)]
    short: String,
}

/// What has been reported of a step.
#[derive(Debug, Default)]
struct Step {
    started: bool,
    ended: bool,
}

/// The first step that failed, and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Failure {
    /// The step's name (`[2/5] RUN pnpm install`).
    pub step: String,
    /// `BuildKit`'s error.
    pub error: String,
}

impl Failure {
    /// The kind: a failed export or push is the push's, any other step the build's.
    #[must_use]
    pub fn reason(&self) -> FailureReason {
        let step = self.step.to_ascii_lowercase();
        if step.starts_with("exporting to image")
            || step.starts_with("pushing")
            || step.contains("exporting cache")
        {
            FailureReason::Push
        } else {
            FailureReason::Build
        }
    }

    /// In words, for the person.
    #[must_use]
    pub fn message(&self) -> String {
        cut(&format!("{}: {}", self.step, self.error))
    }
}

/// The events of one `buildctl` run, line by line.
#[derive(Debug, Default)]
pub struct Progress {
    steps: BTreeMap<String, Step>,
    partial: BTreeMap<(String, i64), Vec<u8>>,
    debug: bool,
    failure: Option<Failure>,
}

impl Progress {
    /// A run's mapping; `debug` adds the progress of pulls and pushes (decision 22).
    #[must_use]
    pub fn new(debug: bool) -> Self {
        Self {
            debug,
            ..Self::default()
        }
    }

    /// The events of one line of `buildctl`'s standard error.
    pub fn line(&mut self, line: &str) -> Vec<BuildEvent> {
        let line = line.trim_end_matches(['\r', '\n']);
        if line.is_empty() {
            return Vec::new();
        }
        let status = line
            .starts_with('{')
            .then(|| serde_json::from_str::<SolveStatus>(line).ok())
            .flatten();
        let Some(status) = status else {
            return vec![log(LogStream::Stderr, line)];
        };
        let mut out = Vec::new();
        for log in status.logs {
            self.output(&log, &mut out);
        }
        for vertex in &status.vertexes {
            self.vertex(vertex, &mut out);
        }
        for warning in status.warnings {
            let short = decode(&warning.short);
            out.push(log(
                LogStream::Stderr,
                &format!("warning: {}", String::from_utf8_lossy(&short).trim_end()),
            ));
        }
        if self.debug {
            for s in status.statuses {
                if s.completed.is_some() {
                    let size = if s.total > 0 {
                        format!(" {}/{}", s.current, s.total)
                    } else {
                        String::new()
                    };
                    out.push(log(LogStream::Progress, &format!("{}{size} done", s.id)));
                }
            }
        }
        out
    }

    /// The output lines still waiting for their end.
    pub fn finish(&mut self) -> Vec<BuildEvent> {
        let mut out = Vec::new();
        for ((_, stream), bytes) in std::mem::take(&mut self.partial) {
            push_line(stream, &bytes, &mut out);
        }
        out
    }

    /// The first step that failed.
    #[must_use]
    pub fn failure(&self) -> Option<&Failure> {
        self.failure.as_ref()
    }

    fn output(&mut self, entry: &Log, out: &mut Vec<BuildEvent>) {
        let key = (entry.vertex.clone(), entry.stream);
        let buffer = self.partial.entry(key.clone()).or_default();
        buffer.extend_from_slice(&decode(&entry.data));
        while let Some(end) = buffer.iter().position(|b| *b == b'\n') {
            let rest = buffer.split_off(end + 1);
            push_line(entry.stream, &buffer[..end], out);
            *buffer = rest;
        }
        if buffer.len() > PARTIAL_MAX {
            push_line(entry.stream, buffer, out);
            buffer.clear();
        }
        if buffer.is_empty() {
            self.partial.remove(&key);
        }
    }

    fn vertex(&mut self, vertex: &Vertex, out: &mut Vec<BuildEvent>) {
        if vertex.digest.is_empty() {
            return;
        }
        let id = short(&vertex.digest);
        let step = self.steps.entry(vertex.digest.clone()).or_default();
        if step.ended {
            return;
        }
        let event = |status, duration_ms| BuildEvent::Step {
            id: id.clone(),
            name: vertex.name.clone(),
            status,
            duration_ms,
        };
        let ended = vertex.completed.is_some() || !vertex.error.is_empty();
        if !ended {
            if vertex.started.is_some() && !step.started {
                step.started = true;
                out.push(event(StepStatus::Started, None));
            }
            return;
        }
        step.ended = true;
        if vertex.cached && vertex.error.is_empty() {
            out.push(event(StepStatus::Cached, None));
        } else {
            if !step.started && vertex.started.is_some() {
                out.push(event(StepStatus::Started, None));
            }
            step.started = true;
            let duration = match (vertex.started, vertex.completed) {
                (Some(from), Some(to)) => {
                    u64::try_from((to - from).whole_milliseconds().max(0)).ok()
                }
                _ => None,
            };
            if vertex.error.is_empty() {
                out.push(event(StepStatus::Done, duration));
            } else {
                out.push(event(StepStatus::Failed, duration));
                if self.failure.is_none() {
                    self.failure = Some(Failure {
                        step: vertex.name.clone(),
                        error: vertex.error.clone(),
                    });
                }
            }
        }
        // The step's output has ended with it.
        let done: Vec<(String, i64)> = self
            .partial
            .keys()
            .filter(|(v, _)| *v == vertex.digest)
            .cloned()
            .collect();
        for key in done {
            if let Some(bytes) = self.partial.remove(&key) {
                push_line(key.1, &bytes, out);
            }
        }
    }
}

/// A step's id within the build: its digest's first 12 hex digits.
fn short(digest: &str) -> String {
    let hex = digest.split_once(':').map_or(digest, |(_, hex)| hex);
    hex.chars().take(12).collect()
}

fn decode(data: &str) -> Vec<u8> {
    base64::engine::general_purpose::STANDARD
        .decode(data)
        .unwrap_or_default()
}

fn log(stream: LogStream, line: &str) -> BuildEvent {
    BuildEvent::Log {
        stream,
        line: cut(line),
    }
}

/// One line of a step's output; a carriage return keeps what follows it (a progress bar's last
/// state).
fn push_line(stream: i64, bytes: &[u8], out: &mut Vec<BuildEvent>) {
    let text = String::from_utf8_lossy(bytes);
    let text = text.trim_end_matches('\r');
    let text = text.rsplit('\r').next().unwrap_or_default();
    if text.is_empty() {
        return;
    }
    let stream = if stream == 2 {
        LogStream::Stderr
    } else {
        LogStream::Stdout
    };
    out.push(log(stream, text));
}

#[cfg(test)]
mod tests {
    use base64::Engine as _;
    use ever_one_build_api::{BuildEvent, FailureReason, LogStream, StepStatus};
    use serde_json::json;

    use super::Progress;

    const RUN: &str = "sha256:aaaaaaaaaaaa1111111111111111111111111111111111111111111111111111";
    const FROM: &str = "sha256:bbbbbbbbbbbb2222222222222222222222222222222222222222222222222222";
    const PUSH: &str = "sha256:cccccccccccc3333333333333333333333333333333333333333333333333333";

    fn b64(text: &str) -> String {
        base64::engine::general_purpose::STANDARD.encode(text)
    }

    fn steps(events: &[BuildEvent]) -> Vec<(String, StepStatus, Option<u64>)> {
        events
            .iter()
            .filter_map(|e| match e {
                BuildEvent::Step {
                    id,
                    status,
                    duration_ms,
                    ..
                } => Some((id.clone(), *status, *duration_ms)),
                _ => None,
            })
            .collect()
    }

    fn lines(events: &[BuildEvent]) -> Vec<(LogStream, String)> {
        events
            .iter()
            .filter_map(|e| match e {
                BuildEvent::Log { stream, line } => Some((*stream, line.clone())),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn steps_are_reported_once_as_they_start_and_end() {
        let mut p = Progress::new(false);
        let mut events = Vec::new();
        for status in [
            json!({ "vertexes": [
                { "digest": FROM, "name": "[1/2] FROM docker.io/library/node:22", "started": "2026-11-16T03:00:00Z" },
                { "digest": RUN, "name": "[2/2] RUN pnpm install" }
            ]}),
            json!({ "vertexes": [
                { "digest": FROM, "name": "[1/2] FROM docker.io/library/node:22", "started": "2026-11-16T03:00:00Z", "completed": "2026-11-16T03:00:00.250Z", "cached": true },
                { "digest": RUN, "name": "[2/2] RUN pnpm install", "started": "2026-11-16T03:00:01Z" }
            ]}),
            json!({ "vertexes": [
                { "digest": RUN, "name": "[2/2] RUN pnpm install", "started": "2026-11-16T03:00:01Z" }
            ]}),
            json!({ "vertexes": [
                { "digest": RUN, "name": "[2/2] RUN pnpm install", "started": "2026-11-16T03:00:01Z", "completed": "2026-11-16T03:00:03.5Z" }
            ]}),
            json!({ "vertexes": [
                { "digest": RUN, "name": "[2/2] RUN pnpm install", "started": "2026-11-16T03:00:01Z", "completed": "2026-11-16T03:00:03.5Z" }
            ]}),
        ] {
            events.extend(p.line(&status.to_string()));
        }
        assert_eq!(
            steps(&events),
            vec![
                ("bbbbbbbbbbbb".into(), StepStatus::Started, None),
                ("bbbbbbbbbbbb".into(), StepStatus::Cached, None),
                ("aaaaaaaaaaaa".into(), StepStatus::Started, None),
                ("aaaaaaaaaaaa".into(), StepStatus::Done, Some(2500)),
            ]
        );
        assert!(
            matches!(&events[0], BuildEvent::Step { name, .. } if name == "[1/2] FROM docker.io/library/node:22")
        );
        assert!(p.failure().is_none());
    }

    #[test]
    fn output_is_cut_into_lines_per_step_and_stream() {
        let mut p = Progress::new(false);
        let mut events = p.line(
            &json!({ "logs": [
                { "vertex": RUN, "stream": 1, "data": b64("Packages: +12\nProgr"), "timestamp": "2026-11-16T03:00:01Z" },
                { "vertex": RUN, "stream": 2, "data": b64("WARN deprecated\n"), "timestamp": "2026-11-16T03:00:01Z" }
            ]})
            .to_string(),
        );
        events.extend(
            p.line(
                &json!({ "logs": [
                    { "vertex": RUN, "stream": 1, "data": b64("ess: 1/12\rProgress: 12/12\ndone"), "timestamp": "2026-11-16T03:00:02Z" }
                ]})
                .to_string(),
            ),
        );
        // The step's end flushes its unfinished line.
        events.extend(
            p.line(
                &json!({ "vertexes": [
                    { "digest": RUN, "name": "[2/2] RUN pnpm install", "started": "2026-11-16T03:00:01Z", "completed": "2026-11-16T03:00:03Z" }
                ]})
                .to_string(),
            ),
        );
        assert_eq!(
            lines(&events),
            vec![
                (LogStream::Stdout, "Packages: +12".into()),
                (LogStream::Stderr, "WARN deprecated".into()),
                (LogStream::Stdout, "Progress: 12/12".into()),
                (LogStream::Stdout, "done".into()),
            ]
        );
        assert_eq!(p.finish(), [] as [ever_one_build_api::BuildEvent; 0]);
    }

    #[test]
    fn the_first_failure_is_kept_and_a_failed_push_is_the_push() {
        let mut p = Progress::new(false);
        let events = p.line(
            &json!({ "vertexes": [
                { "digest": RUN, "name": "[2/2] RUN pnpm build", "started": "2026-11-16T03:00:01Z", "completed": "2026-11-16T03:00:02Z", "error": "process \"/bin/sh -c pnpm build\" did not complete successfully: exit code: 1" }
            ]})
            .to_string(),
        );
        assert_eq!(
            steps(&events),
            vec![
                ("aaaaaaaaaaaa".into(), StepStatus::Started, None),
                ("aaaaaaaaaaaa".into(), StepStatus::Failed, Some(1000)),
            ]
        );
        let failure = p.failure().unwrap().clone();
        assert_eq!(failure.reason(), FailureReason::Build);
        assert!(
            failure
                .message()
                .starts_with("[2/2] RUN pnpm build: process")
        );
        let mut push = Progress::new(false);
        push.line(
            &json!({ "vertexes": [
                { "digest": PUSH, "name": "exporting to image", "started": "2026-11-16T03:00:01Z", "error": "failed to push: 401 Unauthorized" }
            ]})
            .to_string(),
        );
        assert_eq!(push.failure().unwrap().reason(), FailureReason::Push);
    }

    #[test]
    fn buildctl_messages_warnings_and_debug_progress_are_lines() {
        let mut p = Progress::new(true);
        let mut events = p.line("error: failed to solve: failed to read dockerfile");
        events.extend(
            p.line(
                &json!({
                    "warnings": [{ "vertex": RUN, "level": 1, "short": b64("FromAsCasing: 'as' and 'FROM' keywords' casing do not match\n") }],
                    "statuses": [
                        { "id": "pushing layers", "current": 3, "total": 3, "timestamp": "2026-11-16T03:00:02Z", "completed": "2026-11-16T03:00:02Z" },
                        { "id": "sha256:1234", "current": 1, "timestamp": "2026-11-16T03:00:02Z" }
                    ]
                })
                .to_string(),
            ),
        );
        assert_eq!(
            lines(&events),
            vec![
                (
                    LogStream::Stderr,
                    "error: failed to solve: failed to read dockerfile".into()
                ),
                (
                    LogStream::Stderr,
                    "warning: FromAsCasing: 'as' and 'FROM' keywords' casing do not match".into()
                ),
                (LogStream::Progress, "pushing layers 3/3 done".into()),
            ]
        );
        // Without debug, pulls and pushes are not lines.
        let mut quiet = Progress::new(false);
        let events = quiet.line(
            &json!({ "statuses": [{ "id": "pushing layers", "current": 3, "total": 3, "timestamp": "2026-11-16T03:00:02Z", "completed": "2026-11-16T03:00:02Z" }] })
                .to_string(),
        );
        assert_eq!(events, [] as [ever_one_build_api::BuildEvent; 0]);
    }
}
