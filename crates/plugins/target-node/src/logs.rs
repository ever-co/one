//! Hosting logs from nodes (spec 037 / H16): a node's agent ships what its workloads write,
//! each line labelled with its workload (`<environment>/<resource>`, process, replica,
//! release). This sink keeps a line only when the resource is placed on that node's target and
//! in that environment, as the status push checks, so a node cannot file lines under another
//! server's resource or another workspace. It reads each line's level, folds a stack trace's
//! continuation lines into the line before them, and writes the records through the
//! [`LogSinks`] slot with where they ran ([`Hosting`]); the logs plugin keeps them under its body,
//! rate and retention rules.
//!
//! The edge's access lines (no workload, source `edge`; spec 037 / H16 decision 21) are
//! kept as `request` records of the route's resource under the same placement check: `route` the
//! host and path, the attributes `method`, `path`, `status`, `duration_ms`, `bytes_out`,
//! `upstream`, `ua_family`, `referrer_host` and `client_ip` as the workspace's client address
//! mode says ([`ClientAddresses`]: its /24 or /48 unless set, the address, or none). Per-ref
//! instances (`res_x@ref`) wait for their own rows (status waits).
//!
//! A replica that shows more series of its own than it keeps (spec 037 / H16 decision 16) is
//! reported by an [`Event::APP_SERIES_DROPPED`] event, kept here as a `system` record of the
//! resource under the same placement check.

use std::collections::BTreeMap;
use std::sync::Arc;

use ever_one_deploy_api::workload_target::TargetDirectory;
use ever_one_logs_api::address::{ClientAddress, ClientAddresses};
use ever_one_logs_api::{Hosting, Level, LogEntry, LogSinks, Provenance, Source, Stream};
use ever_one_node_proto::frame::{Event, LineWorkload, LogBatch, LogLine};
use ever_one_project_registry_api::{ProjectDirectory, ProjectRef};
use ever_one_resources_api::slots::{ResourceSnapshot, ResourceSpecs};
use serde_json::Value;
use time::OffsetDateTime;

/// A line that starts within this of the one before it (same replica and stream) and looks
/// like a continuation is folded into it.
const FOLD_WITHIN_MS: u64 = 50;

/// A folded record stops growing at this many bytes: the next continuation starts a record.
const MAX_FOLDED_BYTES: usize = 8 * 1024;

/// Keeps the hosting lines nodes send.
#[derive(Clone)]
pub struct LogsSink {
    directory: TargetDirectory,
    specs: ResourceSpecs,
    projects: ProjectDirectory,
    sinks: LogSinks,
    addresses: ClientAddresses,
}

impl std::fmt::Debug for LogsSink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LogsSink").finish_non_exhaustive()
    }
}

impl LogsSink {
    /// The sink over the platform's slots (every workspace's client addresses anonymised
    /// until [`LogsSink::with_addresses`]).
    #[must_use]
    pub fn new(
        directory: TargetDirectory,
        specs: ResourceSpecs,
        projects: ProjectDirectory,
        sinks: LogSinks,
    ) -> Self {
        Self {
            directory,
            specs,
            projects,
            sinks,
            addresses: ClientAddresses::new(),
        }
    }

    /// The sink, reading each workspace's client address mode from `addresses`.
    #[must_use]
    pub fn with_addresses(mut self, addresses: ClientAddresses) -> Self {
        self.addresses = addresses;
        self
    }

    /// Keeps `server`'s edge access lines as `request` records of their routes' resources;
    /// how many were written.
    ///
    /// # Errors
    /// The slots' storage failures.
    pub async fn requests(
        &self,
        server: &str,
        lines: Vec<LogLine>,
    ) -> Result<usize, ever_one_core::OneError> {
        let mut by_scope: BTreeMap<String, Vec<EdgeAccess>> = BTreeMap::new();
        for line in lines {
            if line.source != EDGE_SOURCE || line.workload.is_some() {
                continue;
            }
            let Ok(access) = serde_json::from_str::<EdgeAccess>(&line.text) else {
                continue;
            };
            if let Some(scope) = scope_of(&access.route) {
                by_scope.entry(scope).or_default().push(access);
            }
        }
        let mut written = 0;
        for (scope, list) in by_scope {
            let Some((snapshot, project)) = self.placed(server, &scope).await? else {
                tracing::debug!(%server, %scope, "target-node: requests of a workload that is not placed on this node");
                continue;
            };
            let mode = self.addresses.mode(snapshot.workspace).await;
            let at = Where {
                environment: &snapshot.environment_id,
                resource: &snapshot.id,
                target: snapshot.placement.as_ref().map(|p| p.target.clone()),
                server,
            };
            let entries: Vec<LogEntry> = list.iter().map(|a| a.entry(&at, mode)).collect();
            written += entries.len();
            self.sinks
                .write(snapshot.workspace, &project, entries)
                .await?;
        }
        Ok(written)
    }

    /// Keeps `server`'s workload lines; how many records were written.
    ///
    /// # Errors
    /// The slots' storage failures.
    pub async fn store(
        &self,
        server: &str,
        lines: Vec<LogLine>,
    ) -> Result<usize, ever_one_core::OneError> {
        let mut by_scope: BTreeMap<String, Vec<(LineWorkload, LogLine)>> = BTreeMap::new();
        for mut line in lines {
            if let Some(workload) = line.workload.take() {
                by_scope
                    .entry(workload.scope.clone())
                    .or_default()
                    .push((workload, line));
            }
        }
        let mut written = 0;
        for (scope, lines) in by_scope {
            let Some((snapshot, project)) = self.placed(server, &scope).await? else {
                tracing::debug!(%server, %scope, "target-node: lines of a workload that is not placed on this node");
                continue;
            };
            let at = Where {
                environment: &snapshot.environment_id,
                resource: &snapshot.id,
                target: snapshot.placement.as_ref().map(|p| p.target.clone()),
                server,
            };
            let entries: Vec<LogEntry> = fold(lines)
                .into_iter()
                .map(|record| at.entry(record))
                .collect();
            written += entries.len();
            self.sinks
                .write(snapshot.workspace, &project, entries)
                .await?;
        }
        Ok(written)
    }

    /// The resource of `scope` (`<environment>/<resource>`) when it is placed on `server`'s
    /// target, in that environment, and its project is in its workspace.
    async fn placed(
        &self,
        server: &str,
        scope: &str,
    ) -> Result<Option<(ResourceSnapshot, ProjectRef)>, ever_one_core::OneError> {
        let Some((environment, resource)) = scope.split_once('/') else {
            return Ok(None);
        };
        if resource.contains('@') {
            return Ok(None);
        }
        let Some(snapshot) =
            crate::status::placed_on(&self.specs, &self.directory, server, resource).await?
        else {
            return Ok(None);
        };
        if snapshot.environment_id != environment {
            return Ok(None);
        }
        let project = self.projects.by_id(&snapshot.project_id).await?;
        if project.workspace != snapshot.workspace {
            return Ok(None);
        }
        Ok(Some((snapshot, project)))
    }

    /// Keeps an [`Event::APP_SERIES_DROPPED`] event of `server` as a `system` record of the
    /// replica's resource; whether it was kept.
    ///
    /// # Errors
    /// The slots' storage failures.
    pub async fn dropped_series(
        &self,
        server: &str,
        event: &Event,
    ) -> Result<bool, ever_one_core::OneError> {
        let field = |key: &str| event.data.get(key).and_then(Value::as_str);
        let (Some(scope), Some(dropped)) = (field("scope"), event.data["dropped"].as_u64()) else {
            return Ok(false);
        };
        let Some((snapshot, project)) = self.placed(server, scope).await? else {
            return Ok(false);
        };
        let process = field("process").unwrap_or_default();
        let kept = event.data["kept"].as_u64().unwrap_or_default();
        let at_ns = i128::from(event.at_ms) * 1_000_000;
        let entry = LogEntry {
            id: None,
            request_id: String::new(),
            route: String::new(),
            tier: String::new(),
            cache_hit: false,
            provenance: Provenance::default(),
            timestamp: OffsetDateTime::from_unix_timestamp_nanos(at_ns)
                .unwrap_or_else(|_| OffsetDateTime::now_utc()),
            level: Level::Warn,
            source: Source::System,
            deployment_id: None,
            env: Some(snapshot.environment_id.clone()),
            message: Some(format!(
                "{dropped} series of the metrics of `{process}` dropped: a replica keeps {kept}"
            )),
            attributes: Some(BTreeMap::from([
                ("dropped".to_owned(), Value::from(dropped)),
                ("kept".to_owned(), Value::from(kept)),
                ("reason".to_owned(), Value::from("app_series_limit")),
            ])),
            replay: None,
            degradation: None,
            hosting: Hosting {
                resource_id: Some(snapshot.id.clone()),
                process_key: field("replica").map(|r| format!("{process}/{r}")),
                release_id: field("release")
                    .filter(|r| r.starts_with("rel_") && r.len() <= 64)
                    .map(str::to_owned),
                target_id: snapshot.placement.as_ref().map(|p| p.target.clone()),
                node_id: Some(server.to_owned()),
                stream: None,
            },
        };
        self.sinks
            .write(snapshot.workspace, &project, vec![entry])
            .await?;
        Ok(true)
    }
}

impl ever_one_node_proto::NodeSink for LogsSink {
    fn event(&self, server: &str, event: &Event) {
        if event.kind != Event::APP_SERIES_DROPPED {
            return;
        }
        let (sink, server, event) = (self.clone(), server.to_owned(), event.clone());
        tokio::spawn(async move {
            if let Err(e) = sink.dropped_series(&server, &event).await {
                tracing::warn!(%server, error = %e, "target-node: a node's dropped-series report could not be kept");
            }
        });
    }

    fn logs(&self, server: &str, batch: &LogBatch) {
        let requests: Vec<LogLine> = batch
            .lines
            .iter()
            .filter(|l| l.workload.is_none() && l.source == EDGE_SOURCE)
            .cloned()
            .collect();
        if !requests.is_empty() {
            let (sink, server) = (self.clone(), server.to_owned());
            tokio::spawn(async move {
                if let Err(e) = sink.requests(&server, requests).await {
                    tracing::warn!(%server, error = %e, "target-node: a node's request records could not be kept");
                }
            });
        }
        let lines: Vec<LogLine> = batch
            .lines
            .iter()
            .filter(|l| l.workload.is_some())
            .cloned()
            .collect();
        if lines.is_empty() {
            return;
        }
        let (sink, server) = (self.clone(), server.to_owned());
        tokio::spawn(async move {
            if let Err(e) = sink.store(&server, lines).await {
                tracing::warn!(%server, error = %e, "target-node: a node's log lines could not be kept");
            }
        });
    }
}

/// The sink as the node sinks registry takes it.
#[must_use]
pub fn sink(
    directory: TargetDirectory,
    specs: ResourceSpecs,
    projects: ProjectDirectory,
    sinks: LogSinks,
) -> Arc<LogsSink> {
    Arc::new(LogsSink::new(directory, specs, projects, sinks))
}

/// Adds the sink to the node sinks registry when the slots it needs are there.
pub(crate) fn register(r: &ever_one_plugin_api::Resources, directory: TargetDirectory) {
    if let (Some(sinks), Some(specs), Some(logs)) = (
        r.get::<ever_one_node_proto::NodeSinks>(),
        r.get::<ResourceSpecs>(),
        r.get::<LogSinks>(),
    ) {
        let sink = LogsSink::new(
            directory,
            specs,
            r.get::<ProjectDirectory>().unwrap_or_default(),
            logs,
        )
        .with_addresses(r.get::<ClientAddresses>().unwrap_or_default());
        sinks.add(Arc::new(sink));
    }
}

/// The source the agent's access lines carry.
const EDGE_SOURCE: &str = "edge";

/// The longest path a request record keeps.
const MAX_PATH_BYTES: usize = 1_024;

/// An access line as the agent ships it (`runner-agent::edge::access::AccessLine`).
#[derive(Debug, Default, serde::Deserialize)]
#[serde(default)]
struct EdgeAccess {
    at_ms: u64,
    route: String,
    host: String,
    method: String,
    path: String,
    status: u16,
    bytes: u64,
    duration_ms: u64,
    upstream: String,
    client: String,
    referrer: String,
    ua_family: String,
}

/// The workload a route id names (`<environment>/<resource>/<route>`, with what follows for a
/// certificate One holds).
fn scope_of(route: &str) -> Option<String> {
    let mut parts = route.splitn(3, '/');
    let (environment, resource, rest) = (parts.next()?, parts.next()?, parts.next()?);
    (!environment.is_empty() && !resource.is_empty() && !rest.is_empty())
        .then(|| format!("{environment}/{resource}"))
}

/// `text` cut to `max` bytes at a character boundary.
fn cut(text: &str, max: usize) -> &str {
    if text.len() <= max {
        return text;
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

impl EdgeAccess {
    /// The `request` record of this line, its client address as `mode` keeps it. Its path
    /// never keeps a query string, whatever the node sent.
    fn entry(&self, at: &Where<'_>, mode: ClientAddress) -> LogEntry {
        let path = self.path.split(['?', '#']).next().unwrap_or_default();
        let path = cut(path, MAX_PATH_BYTES);
        let method = cut(&self.method, 16);
        let level = match self.status {
            500.. => Level::Error,
            400..=499 => Level::Warn,
            _ => Level::Info,
        };
        let mut attributes = BTreeMap::from([
            ("method".to_owned(), Value::from(method)),
            ("path".to_owned(), Value::from(path)),
            ("status".to_owned(), Value::from(self.status)),
            ("duration_ms".to_owned(), Value::from(self.duration_ms)),
            ("bytes_out".to_owned(), Value::from(self.bytes)),
        ]);
        for (key, value, max) in [
            ("upstream", &self.upstream, 128),
            ("ua_family", &self.ua_family, 32),
            ("referrer_host", &self.referrer, 253),
        ] {
            if !value.is_empty() {
                attributes.insert(key.to_owned(), Value::from(cut(value, max)));
            }
        }
        if let Some(ip) = mode.apply(&self.client) {
            attributes.insert("client_ip".to_owned(), Value::from(ip));
        }
        let at_ns = i128::from(self.at_ms) * 1_000_000;
        LogEntry {
            id: None,
            request_id: String::new(),
            route: format!("{}{path}", cut(&self.host, 253)),
            tier: String::new(),
            cache_hit: false,
            provenance: Provenance::default(),
            timestamp: OffsetDateTime::from_unix_timestamp_nanos(at_ns)
                .unwrap_or_else(|_| OffsetDateTime::now_utc()),
            level,
            source: Source::Request,
            deployment_id: None,
            env: Some(at.environment.to_owned()),
            message: Some(format!(
                "{method} {path} {} {} ms",
                self.status, self.duration_ms
            )),
            attributes: Some(attributes),
            replay: None,
            degradation: None,
            hosting: Hosting {
                resource_id: Some(at.resource.to_owned()),
                process_key: None,
                release_id: None,
                target_id: at.target.clone(),
                node_id: Some(at.server.to_owned()),
                stream: None,
            },
        }
    }
}

/// One record: a line and the continuation lines folded into it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Record {
    pub(crate) workload: LineWorkload,
    pub(crate) at_ms: u64,
    /// When its last line was written (the next continuation is measured from it).
    pub(crate) last_ms: u64,
    pub(crate) stderr: bool,
    pub(crate) level: Level,
    pub(crate) text: String,
}

/// Where a resource's records ran.
struct Where<'a> {
    environment: &'a str,
    resource: &'a str,
    target: Option<String>,
    server: &'a str,
}

impl Where<'_> {
    fn entry(&self, record: Record) -> LogEntry {
        let at_ns = i128::from(record.at_ms) * 1_000_000;
        let release = record
            .workload
            .release
            .filter(|r| r.starts_with("rel_") && r.len() <= 64);
        LogEntry {
            id: None,
            request_id: String::new(),
            route: String::new(),
            tier: String::new(),
            cache_hit: false,
            provenance: Provenance::default(),
            timestamp: OffsetDateTime::from_unix_timestamp_nanos(at_ns)
                .unwrap_or_else(|_| OffsetDateTime::now_utc()),
            level: record.level,
            source: Source::Runtime,
            deployment_id: None,
            env: Some(self.environment.to_owned()),
            message: Some(record.text),
            attributes: None,
            replay: None,
            degradation: None,
            hosting: Hosting {
                resource_id: Some(self.resource.to_owned()),
                process_key: Some(format!(
                    "{}/{}",
                    record.workload.process, record.workload.replica
                )),
                release_id: release,
                target_id: self.target.clone(),
                node_id: Some(self.server.to_owned()),
                stream: Some(if record.stderr {
                    Stream::Stderr
                } else {
                    Stream::Stdout
                }),
            },
        }
    }
}

/// The records of one workload's lines: each line's level read, continuation lines folded.
pub(crate) fn fold(lines: Vec<(LineWorkload, LogLine)>) -> Vec<Record> {
    let mut out: Vec<Record> = Vec::new();
    // The open record of each replica and stream, by its index in `out`.
    let mut open: BTreeMap<(String, u32, bool), usize> = BTreeMap::new();
    for (workload, line) in lines {
        let stderr = line.stream == ever_one_node_proto::frame::Stream::Stderr;
        let key = (workload.process.clone(), workload.replica, stderr);
        if let Some(&i) = open.get(&key) {
            let record = &mut out[i];
            if continues(&line.text)
                && line.at_ms.saturating_sub(record.last_ms) <= FOLD_WITHIN_MS
                && record.text.len() + 1 + line.text.len() <= MAX_FOLDED_BYTES
            {
                record.text.push('\n');
                record.text.push_str(&line.text);
                record.last_ms = record.last_ms.max(line.at_ms);
                continue;
            }
        }
        open.insert(key, out.len());
        out.push(Record {
            level: level_of(&line.text),
            workload,
            at_ms: line.at_ms,
            last_ms: line.at_ms,
            stderr,
            text: line.text,
        });
    }
    out
}

/// Whether `text` continues the line before it (a stack trace's frame or cause).
fn continues(text: &str) -> bool {
    text.starts_with([' ', '\t'])
        || text.starts_with("at ")
        || text.starts_with("Caused by")
        || text.starts_with("Traceback")
}

/// The level a line says it is: a JSON `level`/`severity`/`lvl`, a logfmt `level=`, or a
/// leading word (`ERROR`, `WARN`, `[error]`, glog's `E1107`); else `info`. Standard error
/// alone does not make a line an error.
pub(crate) fn level_of(text: &str) -> Level {
    let trimmed = text.trim_start();
    if trimmed.starts_with('{')
        && let Ok(Value::Object(fields)) = serde_json::from_str::<Value>(trimmed)
    {
        for key in ["level", "severity", "lvl"] {
            match fields.get(key) {
                Some(Value::String(s)) => {
                    if let Some(level) = named(s) {
                        return level;
                    }
                }
                Some(Value::Number(n)) => {
                    if let Some(n) = n.as_u64() {
                        return numbered(n);
                    }
                }
                _ => {}
            }
        }
        return Level::Info;
    }
    for pair in trimmed.split_ascii_whitespace() {
        if let Some(value) = pair
            .strip_prefix("level=")
            .or_else(|| pair.strip_prefix("lvl="))
            && let Some(level) = named(value.trim_matches('"'))
        {
            return level;
        }
    }
    let first = trimmed
        .split(|c: char| c.is_ascii_whitespace() || c == ':')
        .next()
        .unwrap_or("");
    let word = first.trim_matches(['[', ']']);
    if let Some(level) = named(word) {
        return level;
    }
    glog(first).unwrap_or(Level::Info)
}

/// A level's name, any case.
fn named(name: &str) -> Option<Level> {
    match name.to_ascii_lowercase().as_str() {
        "trace" | "debug" | "dbg" => Some(Level::Debug),
        "info" | "information" | "notice" => Some(Level::Info),
        "warn" | "warning" => Some(Level::Warn),
        "error" | "err" | "fatal" | "critical" | "crit" | "panic" | "alert" | "emerg" => {
            Some(Level::Error)
        }
        _ => None,
    }
}

/// A numbered level (10 trace … 60 fatal, as Node's common loggers write them).
const fn numbered(n: u64) -> Level {
    match n {
        0..=20 => Level::Debug,
        21..=30 => Level::Info,
        31..=40 => Level::Warn,
        _ => Level::Error,
    }
}

/// glog's prefix: a level letter and the month and day (`E1107`).
fn glog(word: &str) -> Option<Level> {
    let mut chars = word.chars();
    let letter = chars.next()?;
    let digits: String = chars.collect();
    if digits.len() != 4 || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    match letter {
        'I' => Some(Level::Info),
        'W' => Some(Level::Warn),
        'E' | 'F' => Some(Level::Error),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use ever_one_logs_api::Level;
    use ever_one_node_proto::frame::{LineWorkload, LogLine, Stream};

    use super::{fold, level_of};

    /// An access line becomes a `request` record: its route the host and path, its level by
    /// status, its client address as the workspace's mode keeps it, never in full otherwise.
    #[test]
    fn an_access_line_is_a_request_record() {
        use ever_one_logs_api::Source;
        use ever_one_logs_api::address::ClientAddress;

        let access: super::EdgeAccess = serde_json::from_value(serde_json::json!({
            "at_ms": 1_764_400_000_000_u64, "route": "env_1/res_1/http~crt_1", "host": "shop.test",
            "method": "POST", "path": "/cart", "status": 502, "bytes": 0, "duration_ms": 30_001,
            "client": "203.0.113.9", "ua_family": "curl", "unknown": "ignored",
        }))
        .unwrap();
        assert_eq!(
            super::scope_of(&access.route).as_deref(),
            Some("env_1/res_1")
        );
        assert_eq!(super::scope_of("res_a/http"), None);
        let at = super::Where {
            environment: "env_1",
            resource: "res_1",
            target: Some("tgt_1".into()),
            server: "srv_1",
        };
        let entry = access.entry(&at, ClientAddress::Anonymised);
        assert_eq!(entry.source, Source::Request);
        assert_eq!(entry.level, Level::Error);
        assert_eq!(entry.route, "shop.test/cart");
        assert_eq!(entry.hosting.resource_id.as_deref(), Some("res_1"));
        assert_eq!(entry.hosting.node_id.as_deref(), Some("srv_1"));
        let attributes = entry.attributes.as_ref().unwrap();
        assert_eq!(attributes["client_ip"], "203.0.113.0");
        assert_eq!(attributes["status"], 502);
        assert_eq!(attributes["ua_family"], "curl");
        assert!(
            !attributes.contains_key("upstream"),
            "the edge answered itself"
        );
        assert!(
            !serde_json::to_string(&entry)
                .unwrap()
                .contains("203.0.113.9")
        );
        let off = access.entry(&at, ClientAddress::Off);
        assert!(!off.attributes.unwrap().contains_key("client_ip"));
        let full = access.entry(&at, ClientAddress::Full);
        assert_eq!(full.attributes.unwrap()["client_ip"], "203.0.113.9");
        // A query string a node left on the path is not kept.
        let with_query = super::EdgeAccess {
            path: "/reset?token=abc".into(),
            ..super::EdgeAccess::default()
        };
        let entry = with_query.entry(&at, ClientAddress::Off);
        assert_eq!(entry.attributes.unwrap()["path"], "/reset");
        assert!(!entry.route.contains("token") && !entry.message.unwrap().contains("token"));
    }

    #[test]
    fn levels_are_read_from_json_logfmt_and_leading_words() {
        for (text, level) in [
            (r#"{"level":"error","msg":"x"}"#, Level::Error),
            (r#"{"severity":"WARNING"}"#, Level::Warn),
            (r#"{"level":50,"msg":"pino"}"#, Level::Error),
            (r#"{"level":30}"#, Level::Info),
            (r#"{"msg":"no level"}"#, Level::Info),
            ("ts=1 level=warn msg=slow", Level::Warn),
            (r#"lvl="debug" x=1"#, Level::Debug),
            ("ERROR: boom", Level::Error),
            ("[error] boom", Level::Error),
            ("WARN slow", Level::Warn),
            ("E1107 12:00:00.000 1 main.go:1] boom", Level::Error),
            ("W1107 12:00:00.000 1 main.go:1] hm", Level::Warn),
            ("GET / 200", Level::Info),
            ("Errors happen", Level::Info),
            ("", Level::Info),
        ] {
            assert_eq!(level_of(text), level, "{text}");
        }
    }

    fn line(at_ms: u64, stream: Stream, text: &str, replica: u32) -> (LineWorkload, LogLine) {
        (
            LineWorkload {
                scope: "env_1/res_1".into(),
                process: "web".into(),
                replica,
                release: None,
            },
            LogLine {
                at_ms,
                source: "c".into(),
                stream,
                text: text.into(),
                workload: None,
            },
        )
    }

    #[test]
    fn a_stack_trace_folds_into_the_line_before_it() {
        let records = fold(vec![
            line(1_000, Stream::Stderr, "ERROR boom", 0),
            line(1_001, Stream::Stdout, "GET / 200", 0),
            line(1_002, Stream::Stderr, "    at handler (app.js:1)", 0),
            line(1_003, Stream::Stderr, "Caused by: io", 0),
            line(1_004, Stream::Stderr, "  at other replica", 1),
            line(2_000, Stream::Stderr, "    at too late", 0),
            line(
                2_010,
                Stream::Stdout,
                "Traceback (most recent call last):",
                0,
            ),
        ]);
        let texts: Vec<&str> = records.iter().map(|r| r.text.as_str()).collect();
        assert_eq!(
            texts,
            [
                "ERROR boom\n    at handler (app.js:1)\nCaused by: io",
                "GET / 200",
                "  at other replica",
                "    at too late",
                "Traceback (most recent call last):",
            ]
        );
        assert_eq!(records[0].level, Level::Error);
        assert_eq!((records[0].at_ms, records[0].last_ms), (1_000, 1_003));
        assert!(records[0].stderr && !records[1].stderr);
    }

    #[test]
    fn a_folded_record_stops_at_eight_kib() {
        let long = format!("  {}", "x".repeat(5_000));
        let records = fold(vec![
            line(1, Stream::Stderr, "panic", 0),
            line(2, Stream::Stderr, &long, 0),
            line(3, Stream::Stderr, &long, 0),
        ]);
        assert_eq!(records.len(), 2);
        assert!(
            records
                .iter()
                .all(|r| r.text.len() <= super::MAX_FOLDED_BYTES)
        );
    }
}
