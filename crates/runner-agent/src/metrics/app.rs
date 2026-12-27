//! An app's own metrics (spec 037 / H16 decision 16): a process that declares `metrics: { port,
//! path }` runs replicas that carry [`LABEL_METRICS`]. Every [`EVERY_TICKS`] readings (30 s) the
//! agent asks each such replica for the Prometheus text format at its address on its network, names
//! each series `app_<name>` (lower case, `:` as `_`) and keeps the replica's first [`MAX_SERIES`]
//! series: a later one is dropped and counted. The count reaches One as a [`DROPPED`] event (at
//! most one an hour per replica), which One files as a `system` record of the resource.
//!
//! - The points go into the ring with the container's, so the minute's aggregate (mean,
//!   lowest, highest, last, count) is what a counter's or a gauge's minute is: a counter's
//!   rate is a query's business.
//! - An app's label that names one of One's own (`resource`, `process`, …, or `scope`) is kept
//!   as `exported_<label>`; a series with more than [`MAX_OWN_LABELS`] labels of its own, or
//!   one the catalogue refuses, is dropped and counted.
//! - A replica that does not answer within [`TIMEOUT`], answers more than [`MAX_BODY`] bytes,
//!   or answers with an error status yields nothing that round.
//!
//! [`LABEL_METRICS`]: ever_one_node_proto::runtime::LABEL_METRICS

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use ever_one_metrics_api::catalogue::{self, APP_MAX_LABELS, SCOPE_LABELS};
use ever_one_node_proto::frame::{Event, Sample};
use ever_one_node_proto::runtime::MetricsEndpoint;
use serde_json::json;

use super::Target;

/// A replica is read every this many readings: 30 s.
pub const EVERY_TICKS: u64 = 3;
/// The series a replica keeps (decision 16).
pub const MAX_SERIES: usize = 200;
/// The labels of its own an app's series may carry: the store adds `resource`, `node`,
/// `target`, `process`, `replica` and `release` within the catalogue's [`APP_MAX_LABELS`].
pub const MAX_OWN_LABELS: usize = APP_MAX_LABELS - 6;
/// A reading's longest wait.
pub const TIMEOUT: Duration = Duration::from_secs(5);
/// A reading's largest answer.
pub const MAX_BODY: usize = 4 << 20;
/// The event that reports a replica's dropped series.
pub const DROPPED: &str = Event::APP_SERIES_DROPPED;
/// A replica's drops are reported at most this often.
const REPORT_EVERY_MS: u64 = 3_600_000;

/// One sample of the text format: the metric's name, its labels, its value.
pub type Line = (String, BTreeMap<String, String>, f64);

/// The text format's samples. Comments, blank lines, lines that do not parse and values that
/// are not finite are left out; a sample's timestamp is ignored (the reading's time counts).
#[must_use]
pub fn parse(text: &str) -> Vec<Line> {
    text.lines().filter_map(line).collect()
}

fn line(raw: &str) -> Option<Line> {
    let raw = raw.trim();
    if raw.is_empty() || raw.starts_with('#') {
        return None;
    }
    let name_end = raw.find(|c: char| c == '{' || c.is_whitespace())?;
    let name = &raw[..name_end];
    let mut rest = &raw[name_end..];
    let mut labels = BTreeMap::new();
    if let Some(inner) = rest.strip_prefix('{') {
        let (parsed, after) = label_set(inner)?;
        labels = parsed;
        rest = after;
    }
    let value: f64 = rest.split_whitespace().next()?.parse().ok()?;
    (value.is_finite() && !name.is_empty()).then(|| (name.to_owned(), labels, value))
}

/// The labels of `a="x",b="y"}…` and what follows the `}`.
fn label_set(mut s: &str) -> Option<(BTreeMap<String, String>, &str)> {
    let mut labels = BTreeMap::new();
    loop {
        s = s.trim_start();
        if let Some(after) = s.strip_prefix('}') {
            return Some((labels, after));
        }
        let eq = s.find('=')?;
        let key = s[..eq].trim().to_owned();
        s = s[eq + 1..].trim_start().strip_prefix('"')?;
        let mut value = String::new();
        let mut chars = s.char_indices();
        let end = loop {
            let (at, c) = chars.next()?;
            match c {
                '\\' => match chars.next()?.1 {
                    'n' => value.push('\n'),
                    other => value.push(other),
                },
                '"' => break at,
                c => value.push(c),
            }
        };
        s = s[end + 1..].trim_start();
        s = s.strip_prefix(',').unwrap_or(s);
        labels.insert(key, value);
    }
}

/// The series name of an app's metric, when it makes one the catalogue takes.
#[must_use]
pub fn series_name(name: &str) -> Option<String> {
    let mut out = String::from(catalogue::APP_PREFIX);
    out.extend(name.chars().map(|c| {
        if c == ':' {
            '_'
        } else {
            c.to_ascii_lowercase()
        }
    }));
    catalogue::is_app_series(&out).then_some(out)
}

/// A replica's series: its name and labels.
type Key = (String, BTreeMap<String, String>);

/// What the agent remembers between readings: each replica's kept series (the first
/// [`MAX_SERIES`] it showed) and when its drops were last reported.
#[derive(Debug, Default)]
pub struct Scraper {
    kept: BTreeMap<String, BTreeSet<Key>>,
    reported: BTreeMap<String, u64>,
}

impl Scraper {
    /// The points of one reading of `target` at `at_ms`, and how many series it dropped.
    pub fn points(&mut self, target: &Target, text: &str, at_ms: u64) -> (Vec<Sample>, usize) {
        let kept = self.kept.entry(target.id.clone()).or_default();
        let mut out = Vec::new();
        let mut dropped = 0;
        for (name, own, value) in parse(text) {
            let Some(name) = series_name(&name) else {
                dropped += 1;
                continue;
            };
            if own.len() > MAX_OWN_LABELS {
                dropped += 1;
                continue;
            }
            let mut labels = target.labels.clone();
            for (label, v) in own {
                let label = if label == "scope" || SCOPE_LABELS.contains(&label.as_str()) {
                    format!("exported_{label}")
                } else {
                    label
                };
                labels.entry(label).or_insert(v);
            }
            if catalogue::check(&name, &labels).is_err() {
                dropped += 1;
                continue;
            }
            let key = (name, labels);
            if !kept.contains(&key) {
                if kept.len() >= MAX_SERIES {
                    dropped += 1;
                    continue;
                }
                kept.insert(key.clone());
            }
            let (name, labels) = key;
            out.push(Sample {
                at_ms,
                name,
                subject: target.id.clone(),
                value,
                labels,
                minute: None,
            });
        }
        (out, dropped)
    }

    /// Forgets the replicas that are gone.
    pub fn retain(&mut self, ids: &BTreeSet<&str>) {
        self.kept.retain(|id, _| ids.contains(id.as_str()));
        self.reported.retain(|id, _| ids.contains(id.as_str()));
    }

    /// The [`DROPPED`] event of `dropped` series of `target`, at most one an hour per replica.
    pub fn report(&mut self, target: &Target, dropped: usize, at_ms: u64) -> Option<Event> {
        if dropped == 0 {
            return None;
        }
        if self
            .reported
            .get(&target.id)
            .is_some_and(|last| at_ms.saturating_sub(*last) < REPORT_EVERY_MS)
        {
            return None;
        }
        self.reported.insert(target.id.clone(), at_ms);
        let label = |key: &str| target.labels.get(key).cloned();
        Some(Event {
            kind: DROPPED.to_owned(),
            at_ms,
            task: None,
            data: json!({
                "scope": label("scope"),
                "process": label("process"),
                "replica": label("replica"),
                "release": label("release"),
                "dropped": dropped,
                "kept": MAX_SERIES,
            }),
        })
    }
}

/// The client the agent reads replicas with. A replica's address is on the node's own bridge,
/// so no proxy is in between. It follows no redirect: a replica could otherwise point the agent
/// at another address it reaches (another workspace's replica, a node-local service) and have
/// that answer filed as its own series. `None` when it cannot be built: no app is read then.
#[must_use]
pub fn client() -> Option<reqwest::Client> {
    reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .ok()
}

/// Reads `endpoint` of the replica at `ip`: the answer, or why there is none. A redirect is
/// an error status (the [`client`] follows none).
///
/// # Errors
/// No answer within [`TIMEOUT`], an error status, an answer over [`MAX_BODY`] or not UTF-8.
pub async fn read(
    client: &reqwest::Client,
    ip: &str,
    endpoint: &MetricsEndpoint,
) -> Result<String, String> {
    let host = if ip.contains(':') {
        format!("[{ip}]")
    } else {
        ip.to_owned()
    };
    let url = format!("http://{host}:{}{}", endpoint.port, endpoint.path);
    let ask = async {
        let mut answer = client
            .get(&url)
            .header("accept", "text/plain;version=0.0.4")
            .send()
            .await
            .map_err(|e| e.without_url().to_string())?;
        if !answer.status().is_success() {
            return Err(format!("status {}", answer.status()));
        }
        let mut body = Vec::new();
        while let Some(chunk) = answer
            .chunk()
            .await
            .map_err(|e| e.without_url().to_string())?
        {
            if body.len() + chunk.len() > MAX_BODY {
                return Err(format!("the answer is over {MAX_BODY} bytes"));
            }
            body.extend_from_slice(&chunk);
        }
        String::from_utf8(body).map_err(|_| "the answer is not UTF-8".to_owned())
    };
    tokio::time::timeout(TIMEOUT, ask)
        .await
        .map_err(|_| format!("no answer within {} s", TIMEOUT.as_secs()))?
}

/// One round: reads every target that declares metrics (concurrently), returns their points
/// and the events of their dropped series.
pub async fn round(
    engine: &dyn crate::engine::Engine,
    client: &reqwest::Client,
    scraper: &mut Scraper,
    targets: &[Target],
    at_ms: u64,
) -> (Vec<Sample>, Vec<Event>) {
    let reads = targets.iter().filter_map(|t| {
        let (network, endpoint) = t.metrics.as_ref()?;
        Some(async move {
            let ip = engine.inspect(&t.id, network).await.ok().and_then(|i| i.ip);
            let Some(ip) = ip else {
                return (t, Err("no address on its network".to_owned()));
            };
            (t, read(client, &ip, endpoint).await)
        })
    });
    let answers = futures_util::future::join_all(reads).await;
    let ids: BTreeSet<&str> = targets.iter().map(|t| t.id.as_str()).collect();
    scraper.retain(&ids);
    let mut points = Vec::new();
    let mut events = Vec::new();
    for (target, answer) in answers {
        match answer {
            Ok(text) => {
                let (more, dropped) = scraper.points(target, &text, at_ms);
                points.extend(more);
                events.extend(scraper.report(target, dropped, at_ms));
            }
            Err(why) => {
                tracing::debug!(container = %target.id, %why, "metrics: an app's metrics could not be read");
            }
        }
    }
    (points, events)
}

#[cfg(test)]
mod tests;
