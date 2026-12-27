//! The node's measurements (spec 037 / H16 decision 12): every [`EVERY`] the agent reads the host
//! (`/proc`) and each managed container's cgroup (v2), keeps the points in a ring of the last hour,
//! and at each minute's end ships one aggregate per series (mean, lowest, highest, last, count) on
//! the outbox's metrics lane, labelled with the workload. One files a container's series only under
//! a resource placed on this node (the target-node sink).
//!
//! - Host series: `node_cpu_percent`, `node_load1`, `node_memory_used_bytes`,
//!   `node_memory_total_bytes`, `node_swap_used_bytes`, `node_net_rx_bytes_rate`,
//!   `node_net_tx_bytes_rate`, `node_disk_read_bytes_rate`, `node_disk_write_bytes_rate`,
//!   `node_pressure_{cpu,memory,io}`.
//! - Container series: `proc_cpu_percent` (of the node), `proc_cpu_cores`,
//!   `proc_cpu_throttled_percent`, `proc_memory_bytes`, `proc_memory_limit_bytes`,
//!   `proc_oom_kills_total`, `proc_disk_{read,write}_bytes_rate`, `proc_pids`.
//! - Rates come from two readings [`EVERY`] apart, so the first point of a series is one
//!   interval late. Per-mount disk space, a container's network namespace and its restarts
//!   wait.
//! - `metrics.ring` answers the ring's points (a live chart's last hour) without waiting for a
//!   minute.
//! - An app's own series (`app_*`): every 30 s from each replica whose process declares
//!   `metrics` ([`app`]).

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use ever_one_node_proto::command::{Command, ErrorCode, Outcome};
use ever_one_node_proto::frame::{Minute, Sample};
use ever_one_node_proto::runtime::{
    LABEL_ENVIRONMENT, LABEL_METRICS, LABEL_PROCESS, LABEL_RELEASE, LABEL_REPLICA, LABEL_RESOURCE,
    MANAGED, MetricsEndpoint, scope_key,
};
use serde_json::json;
use tokio_util::sync::CancellationToken;

use crate::link::CommandHandler;

/// How often the node is read.
pub const EVERY: Duration = Duration::from_secs(10);

/// Points the ring keeps per series: one hour.
pub const RING: usize = 360;

/// What the collector reads: files by path (the host's, or a test's).
pub trait Files: Send + Sync {
    /// The file's text, when it exists and reads.
    fn read(&self, path: &str) -> Option<String>;
}

/// The host's own files.
#[derive(Debug, Default)]
pub struct HostFiles;

impl Files for HostFiles {
    fn read(&self, path: &str) -> Option<String> {
        std::fs::read_to_string(path).ok()
    }
}

// ── parsing ─────────────────────────────────────────────────────────────────

/// The busy and total jiffies of `/proc/stat`'s first line.
#[must_use]
pub fn cpu_times(stat: &str) -> Option<(u64, u64)> {
    let line = stat.lines().find(|l| l.starts_with("cpu "))?;
    let fields: Vec<u64> = line
        .split_whitespace()
        .skip(1)
        .filter_map(|f| f.parse().ok())
        .collect();
    if fields.len() < 4 {
        return None;
    }
    let total: u64 = fields.iter().take(8).sum();
    // idle and iowait are not busy.
    let idle = fields[3] + fields.get(4).copied().unwrap_or(0);
    Some((total.saturating_sub(idle), total))
}

/// How many CPUs `/proc/stat` lists.
#[must_use]
pub fn cpu_count(stat: &str) -> usize {
    stat.lines()
        .filter(|l| l.starts_with("cpu") && !l.starts_with("cpu "))
        .count()
        .max(1)
}

/// A `/proc/meminfo` field, in bytes.
fn meminfo(text: &str, key: &str) -> Option<u64> {
    let line = text.lines().find(|l| l.starts_with(key))?;
    let kib: u64 = line.split_whitespace().nth(1)?.parse().ok()?;
    Some(kib * 1024)
}

/// Memory installed, used (total less available) and swap used, in bytes.
#[must_use]
pub fn memory(text: &str) -> Option<(u64, u64, u64)> {
    let total = meminfo(text, "MemTotal:")?;
    let available = meminfo(text, "MemAvailable:")?;
    let swap = meminfo(text, "SwapTotal:")
        .zip(meminfo(text, "SwapFree:"))
        .map_or(0, |(t, f)| t.saturating_sub(f));
    Some((total, total.saturating_sub(available), swap))
}

/// The 1-minute load of `/proc/loadavg`.
#[must_use]
pub fn load1(text: &str) -> Option<f64> {
    text.split_whitespace().next()?.parse().ok()
}

/// Bytes received and sent by every interface but loopback, from `/proc/net/dev`.
#[must_use]
pub fn net_bytes(text: &str) -> (u64, u64) {
    let mut rx = 0;
    let mut tx = 0;
    for line in text.lines().skip(2) {
        let Some((iface, rest)) = line.split_once(':') else {
            continue;
        };
        if iface.trim() == "lo" {
            continue;
        }
        let fields: Vec<u64> = rest
            .split_whitespace()
            .filter_map(|f| f.parse().ok())
            .collect();
        rx += fields.first().copied().unwrap_or(0);
        tx += fields.get(8).copied().unwrap_or(0);
    }
    (rx, tx)
}

/// Bytes read and written by whole disks, from `/proc/diskstats` (sectors of 512 bytes;
/// partitions, loop and ram devices left out).
#[must_use]
pub fn disk_bytes(text: &str) -> (u64, u64) {
    let mut read = 0;
    let mut written = 0;
    for line in text.lines() {
        let f: Vec<&str> = line.split_whitespace().collect();
        if f.len() < 10 {
            continue;
        }
        let name = f[2];
        let partition = (name.starts_with("nvme") && name.contains('p'))
            || (!name.starts_with("nvme") && name.ends_with(|c: char| c.is_ascii_digit()));
        if partition || name.starts_with("loop") || name.starts_with("ram") {
            continue;
        }
        read += f[5].parse::<u64>().unwrap_or(0) * 512;
        written += f[9].parse::<u64>().unwrap_or(0) * 512;
    }
    (read, written)
}

/// The `some avg10` of a pressure file (`/proc/pressure/cpu`).
#[must_use]
pub fn pressure(text: &str) -> Option<f64> {
    let line = text.lines().find(|l| l.starts_with("some "))?;
    line.split_whitespace()
        .find_map(|f| f.strip_prefix("avg10="))?
        .parse()
        .ok()
}

/// A `key value` field of a cgroup file (`cpu.stat`, `memory.events`, `io.stat`'s pairs).
fn keyed(text: &str, key: &str) -> Option<u64> {
    text.lines().find_map(|l| {
        let (k, v) = l.split_once(' ')?;
        (k == key).then(|| v.trim().parse().ok()).flatten()
    })
}

/// Bytes read and written across a cgroup's devices, from `io.stat`.
#[must_use]
pub fn io_bytes(text: &str) -> (u64, u64) {
    let mut read = 0;
    let mut written = 0;
    for line in text.lines() {
        for pair in line.split_whitespace().skip(1) {
            if let Some(v) = pair.strip_prefix("rbytes=") {
                read += v.parse::<u64>().unwrap_or(0);
            } else if let Some(v) = pair.strip_prefix("wbytes=") {
                written += v.parse::<u64>().unwrap_or(0);
            }
        }
    }
    (read, written)
}

// ── collecting ──────────────────────────────────────────────────────────────

pub mod app;

/// A container to read: its engine id and its workload's labels.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    /// The engine's id.
    pub id: String,
    /// `scope`, `process`, `replica`, `release`.
    pub labels: BTreeMap<String, String>,
    /// Where its own metrics are read: its network and the endpoint ([`app`]).
    pub metrics: Option<(String, MetricsEndpoint)>,
}

/// The labels of a managed container, `None` for any other.
#[must_use]
pub fn target_of(c: &crate::engine::Container) -> Option<Target> {
    if c.labels.get(MANAGED).is_none_or(|v| v != "true") {
        return None;
    }
    let environment = c.labels.get(LABEL_ENVIRONMENT)?;
    let resource = c.labels.get(LABEL_RESOURCE)?;
    let mut labels = BTreeMap::from([("scope".to_owned(), scope_key(environment, resource))]);
    for (key, label) in [
        ("process", LABEL_PROCESS),
        ("replica", LABEL_REPLICA),
        ("release", LABEL_RELEASE),
    ] {
        if let Some(v) = c.labels.get(label) {
            labels.insert(key.to_owned(), v.clone());
        }
    }
    Some(Target {
        id: c.id.clone(),
        labels,
        metrics: c
            .labels
            .get(LABEL_METRICS)
            .and_then(|v| MetricsEndpoint::parse_label(v)),
    })
}

/// The cgroup directories a container's may be under, by runtime and driver.
fn cgroup_dirs(id: &str) -> [String; 3] {
    [
        format!("/sys/fs/cgroup/system.slice/docker-{id}.scope"),
        format!("/sys/fs/cgroup/machine.slice/libpod-{id}.scope"),
        format!("/sys/fs/cgroup/docker/{id}"),
    ]
}

/// Counters remembered between two readings, by series key.
#[derive(Debug, Default)]
pub struct Collector {
    previous: BTreeMap<String, (u64, u64)>,
}

/// One reading's point.
fn point(
    at_ms: u64,
    name: &str,
    subject: &str,
    labels: &BTreeMap<String, String>,
    value: f64,
) -> Sample {
    Sample {
        at_ms,
        name: name.to_owned(),
        subject: subject.to_owned(),
        value,
        labels: labels.clone(),
        minute: None,
    }
}

#[expect(
    clippy::cast_precision_loss,
    reason = "counters far below 2^52 per interval; a metric is a float"
)]
fn per_second(delta: u64, interval: Duration) -> f64 {
    delta as f64 / interval.as_secs_f64().max(0.001)
}

impl Collector {
    /// A collector with no previous reading.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// The change of a counter since the last reading under `key` (none on the first).
    fn delta(&mut self, key: &str, a: u64, b: u64) -> Option<(u64, u64)> {
        let previous = self.previous.insert(key.to_owned(), (a, b));
        previous.map(|(pa, pb)| (a.saturating_sub(pa), b.saturating_sub(pb)))
    }

    /// One reading of the host and of `targets`, at `at_ms`, `interval` after the last.
    #[expect(
        clippy::cast_precision_loss,
        reason = "bytes and jiffies far below 2^52; a metric is a float"
    )]
    pub fn read(
        &mut self,
        files: &dyn Files,
        targets: &[Target],
        at_ms: u64,
        interval: Duration,
    ) -> Vec<Sample> {
        let none = BTreeMap::new();
        let mut out = Vec::new();
        let stat = files.read("/proc/stat").unwrap_or_default();
        let cpus = cpu_count(&stat);
        if let Some((busy, total)) = cpu_times(&stat)
            && let Some((db, dt)) = self.delta("node.cpu", busy, total)
            && dt > 0
        {
            out.push(point(
                at_ms,
                "node_cpu_percent",
                "",
                &none,
                db as f64 * 100.0 / dt as f64,
            ));
        }
        if let Some(load) = files.read("/proc/loadavg").as_deref().and_then(load1) {
            out.push(point(at_ms, "node_load1", "", &none, load));
        }
        if let Some((total, used, swap)) = files.read("/proc/meminfo").as_deref().and_then(memory) {
            out.push(point(
                at_ms,
                "node_memory_total_bytes",
                "",
                &none,
                total as f64,
            ));
            out.push(point(
                at_ms,
                "node_memory_used_bytes",
                "",
                &none,
                used as f64,
            ));
            out.push(point(at_ms, "node_swap_used_bytes", "", &none, swap as f64));
        }
        if let Some(text) = files.read("/proc/net/dev") {
            let (rx, tx) = net_bytes(&text);
            if let Some((drx, dtx)) = self.delta("node.net", rx, tx) {
                out.push(point(
                    at_ms,
                    "node_net_rx_bytes_rate",
                    "",
                    &none,
                    per_second(drx, interval),
                ));
                out.push(point(
                    at_ms,
                    "node_net_tx_bytes_rate",
                    "",
                    &none,
                    per_second(dtx, interval),
                ));
            }
        }
        if let Some(text) = files.read("/proc/diskstats") {
            let (read, written) = disk_bytes(&text);
            if let Some((dr, dw)) = self.delta("node.disk", read, written) {
                out.push(point(
                    at_ms,
                    "node_disk_read_bytes_rate",
                    "",
                    &none,
                    per_second(dr, interval),
                ));
                out.push(point(
                    at_ms,
                    "node_disk_write_bytes_rate",
                    "",
                    &none,
                    per_second(dw, interval),
                ));
            }
        }
        for kind in ["cpu", "memory", "io"] {
            if let Some(p) = files
                .read(&format!("/proc/pressure/{kind}"))
                .as_deref()
                .and_then(pressure)
            {
                out.push(point(at_ms, &format!("node_pressure_{kind}"), "", &none, p));
            }
        }
        for target in targets {
            self.read_container(files, target, cpus, at_ms, interval, &mut out);
        }
        // A container that went away is forgotten.
        let live: Vec<String> = targets.iter().map(|t| t.id.clone()).collect();
        self.previous
            .retain(|k, _| !k.starts_with("c.") || live.iter().any(|id| k.ends_with(id.as_str())));
        out
    }

    #[expect(
        clippy::cast_precision_loss,
        reason = "bytes and microseconds far below 2^52; a metric is a float"
    )]
    fn read_container(
        &mut self,
        files: &dyn Files,
        target: &Target,
        cpus: usize,
        at_ms: u64,
        interval: Duration,
        out: &mut Vec<Sample>,
    ) {
        let Some((dir, cpu)) = cgroup_dirs(&target.id)
            .into_iter()
            .find_map(|d| files.read(&format!("{d}/cpu.stat")).map(|c| (d, c)))
        else {
            return;
        };
        let id = target.id.as_str();
        let labels = &target.labels;
        let interval_us = interval.as_secs_f64() * 1e6;
        if let Some(usage) = keyed(&cpu, "usage_usec") {
            let throttled = keyed(&cpu, "throttled_usec").unwrap_or(0);
            if let Some((du, dthr)) = self.delta(&format!("c.cpu.{id}"), usage, throttled) {
                let cores = du as f64 / interval_us;
                out.push(point(at_ms, "proc_cpu_cores", id, labels, cores));
                out.push(point(
                    at_ms,
                    "proc_cpu_percent",
                    id,
                    labels,
                    cores * 100.0 / cpus as f64,
                ));
                out.push(point(
                    at_ms,
                    "proc_cpu_throttled_percent",
                    id,
                    labels,
                    (dthr as f64 * 100.0 / interval_us).min(100.0),
                ));
            }
        }
        if let Some(bytes) = files
            .read(&format!("{dir}/memory.current"))
            .and_then(|t| t.trim().parse::<u64>().ok())
        {
            out.push(point(at_ms, "proc_memory_bytes", id, labels, bytes as f64));
        }
        // `max` means no limit: the series is left out.
        if let Some(limit) = files
            .read(&format!("{dir}/memory.max"))
            .and_then(|t| t.trim().parse::<u64>().ok())
        {
            out.push(point(
                at_ms,
                "proc_memory_limit_bytes",
                id,
                labels,
                limit as f64,
            ));
        }
        if let Some(kills) = files
            .read(&format!("{dir}/memory.events"))
            .as_deref()
            .and_then(|t| keyed(t, "oom_kill"))
        {
            out.push(point(
                at_ms,
                "proc_oom_kills_total",
                id,
                labels,
                kills as f64,
            ));
        }
        if let Some(text) = files.read(&format!("{dir}/io.stat")) {
            let (read, written) = io_bytes(&text);
            if let Some((dr, dw)) = self.delta(&format!("c.io.{id}"), read, written) {
                out.push(point(
                    at_ms,
                    "proc_disk_read_bytes_rate",
                    id,
                    labels,
                    per_second(dr, interval),
                ));
                out.push(point(
                    at_ms,
                    "proc_disk_write_bytes_rate",
                    id,
                    labels,
                    per_second(dw, interval),
                ));
            }
        }
        if let Some(pids) = files
            .read(&format!("{dir}/pids.current"))
            .and_then(|t| t.trim().parse::<u64>().ok())
        {
            out.push(point(at_ms, "proc_pids", id, labels, pids as f64));
        }
    }
}

// ── the ring and the minutes ────────────────────────────────────────────────

/// The series key of a point: its name, subject and labels.
type Key = (String, String, BTreeMap<String, String>);

/// The last hour of 10-s points, per series.
#[derive(Debug, Default)]
pub struct Ring {
    series: BTreeMap<Key, VecDeque<(u64, f64)>>,
}

impl Ring {
    /// An empty ring.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Keeps `points`; a series keeps its last [`RING`] points, and one not read for an hour
    /// goes.
    pub fn push(&mut self, points: Vec<Sample>) {
        let mut newest = 0;
        for p in points {
            newest = newest.max(p.at_ms);
            let ring = self
                .series
                .entry((p.name, p.subject, p.labels))
                .or_default();
            if ring.len() == RING {
                ring.pop_front();
            }
            ring.push_back((p.at_ms, p.value));
        }
        let hour_ago = newest.saturating_sub(3_600_000);
        self.series
            .retain(|_, ring| ring.back().is_some_and(|(at, _)| *at >= hour_ago));
    }

    /// One aggregate per series of the minute starting at `start_ms`.
    #[must_use]
    pub fn minute(&self, start_ms: u64) -> Vec<Sample> {
        let end = start_ms + 60_000;
        let mut out = Vec::new();
        for ((name, subject, labels), ring) in &self.series {
            let values: Vec<f64> = ring
                .iter()
                .filter(|(at, _)| *at >= start_ms && *at < end)
                .map(|(_, v)| *v)
                .collect();
            let Some(last) = values.last().copied() else {
                continue;
            };
            let count = u16::try_from(values.len()).unwrap_or(u16::MAX);
            let sum: f64 = values.iter().sum();
            out.push(Sample {
                at_ms: start_ms,
                name: name.clone(),
                subject: subject.clone(),
                value: sum / f64::from(count),
                labels: labels.clone(),
                minute: Some(Minute {
                    min: values.iter().copied().fold(f64::INFINITY, f64::min),
                    max: values.iter().copied().fold(f64::NEG_INFINITY, f64::max),
                    last,
                    count,
                }),
            });
        }
        out
    }

    /// The points since `since_ms`, of series named `name` and measuring `subject` when given.
    #[must_use]
    pub fn points(&self, name: Option<&str>, subject: Option<&str>, since_ms: u64) -> Vec<Sample> {
        let mut out = Vec::new();
        for ((n, s, labels), ring) in &self.series {
            if name.is_some_and(|x| x != n) || subject.is_some_and(|x| x != s) {
                continue;
            }
            for (at, value) in ring.iter().filter(|(at, _)| *at >= since_ms) {
                out.push(point(*at, n, s, labels, *value));
            }
        }
        out
    }
}

/// The ring the loop fills and `metrics.ring` reads.
pub type SharedRing = Arc<Mutex<Ring>>;

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

/// Reads every [`EVERY`] and ships each finished minute, while the policy says to send
/// metrics, until `cancel`.
pub async fn metrics_loop(
    engine: Arc<dyn crate::engine::Engine>,
    files: Arc<dyn Files>,
    ring: SharedRing,
    outbox: Arc<crate::link::Outbox>,
    policy: Arc<crate::policy::Policy>,
    cancel: CancellationToken,
) {
    let mut collector = Collector::new();
    let mut apps = app::Scraper::default();
    let client = app::client();
    let mut shipped_minute = now_ms() / 60_000;
    let mut tick: u64 = 0;
    loop {
        tokio::select! {
            () = cancel.cancelled() => return,
            () = tokio::time::sleep(EVERY) => {}
        }
        let targets: Vec<Target> = match engine.containers().await {
            Ok(containers) => containers.iter().filter_map(target_of).collect(),
            Err(e) => {
                tracing::debug!(error = %e, "metrics: the containers could not be listed");
                Vec::new()
            }
        };
        let at = now_ms();
        let mut points = collector.read(files.as_ref(), &targets, at, EVERY);
        tick += 1;
        if tick.is_multiple_of(app::EVERY_TICKS)
            && let Some(client) = &client
        {
            let (more, events) = app::round(engine.as_ref(), client, &mut apps, &targets, at).await;
            points.extend(more);
            if policy.current().metrics {
                for event in events {
                    outbox.event(event);
                }
            }
        }
        let mut guard = ring.lock().unwrap_or_else(PoisonError::into_inner);
        guard.push(points);
        let minute = at / 60_000;
        if minute > shipped_minute {
            let finished = guard.minute((minute - 1) * 60_000);
            drop(guard);
            shipped_minute = minute;
            if policy.current().metrics {
                outbox.metrics(finished);
            }
        }
    }
}

/// `metrics.ring`: the ring's points, payload `{ "name"?, "subject"?, "since_ms"? }`.
pub struct MetricsRing(pub SharedRing);

#[async_trait]
impl CommandHandler for MetricsRing {
    async fn handle(&self, command: &Command) -> Outcome {
        let payload = &command.payload;
        if !payload.is_object() && !payload.is_null() {
            return Outcome::error(ErrorCode::INVALID, "the payload is an object");
        }
        let name = payload.get("name").and_then(serde_json::Value::as_str);
        let subject = payload.get("subject").and_then(serde_json::Value::as_str);
        let since = payload
            .get("since_ms")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0);
        let points = self
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .points(name, subject, since);
        Outcome::Ok {
            value: json!({ "points": points }),
        }
    }
}

#[cfg(test)]
mod tests;
