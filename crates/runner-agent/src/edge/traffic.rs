//! Traffic analytics (spec 037 / H16 decision 21): the agent folds every access line of a
//! workload's route into its minute, per workload (`<environment>/<resource>`) and host asked for.
//! Lines of the edge's own answers (no route) are left out.
//!
//! A minute ships [`SHIP_AFTER_MS`] after it ends, as samples of the catalogue's edge series,
//! each labelled `scope` and `host` (the node's sink files them under the workload's resource):
//!
//! - `edge_requests_rate` per `status_class` (`2xx`, …): requests per second, per 10-s slot;
//! - `edge_bytes_out_rate`: bytes of answer bodies per second, per 10-s slot;
//! - `edge_upstream_errors_rate`: answers 502, 503 and 504 per second, per 10-s slot;
//! - `edge_latency_ms` per `q` (`p50`, `p95`, `p99`): from a fixed-bucket histogram, linear
//!   inside the bucket the rank falls in.
//!
//! and as the minute's top counts ([`TrafficCount`]): the 50 most asked paths (normalised:
//! numbers, UUIDs and hashes as `:id`), the 20 most frequent referrer hosts (the host itself
//! left out) and, when the operator gave the agent a `GeoIP` database ([`Mmdb`]), the 20 most
//! frequent countries. A line that comes after its minute shipped is dropped.

use std::collections::{BTreeMap, HashMap};
use std::net::IpAddr;
use std::sync::{Arc, Mutex, PoisonError};

use ever_one_metrics_api::traffic::{OTHER_KEY, TopKind, cut_key, normalise_path};
use ever_one_node_proto::frame::{Minute, Sample, TrafficCount};

use super::access::AccessLine;

/// A minute ships this long after it ends, so lines still being written land in it.
pub const SHIP_AFTER_MS: u64 = 10_000;

/// The minute's slots: requests and bytes are counted per 10 s.
const SLOT_MS: u64 = 10_000;
const SLOTS: usize = 6;

/// Workloads × hosts one minute holds; lines of more are dropped.
pub const MAX_HOSTS: usize = 200;

/// Distinct keys one host's minute counts per kind; more fall into [`OTHER_KEY`].
const MAX_DISTINCT: [usize; 3] = [500, 100, 250];

/// The latency buckets' upper bounds (ms); a last bucket holds everything slower.
pub const BUCKETS_MS: [u64; 21] = [
    1, 2, 5, 10, 20, 50, 100, 200, 300, 500, 750, 1_000, 1_500, 2_000, 3_000, 5_000, 7_500, 10_000,
    20_000, 30_000, 60_000,
];

/// The quantiles shipped, with their `q` labels.
const QUANTILES: [(f64, &str); 3] = [(0.50, "p50"), (0.95, "p95"), (0.99, "p99")];

/// Answers that say the upstream failed.
const UPSTREAM_ERRORS: [u16; 3] = [502, 503, 504];

/// Country codes by client address.
pub trait Geo: Send + Sync {
    /// The ISO 3166-1 alpha-2 code of `ip`'s country, when the database knows it.
    fn country(&self, ip: IpAddr) -> Option<String>;
}

/// A `GeoIP2` or `GeoLite2` country (or city) database in the MMDB format, which the operator
/// supplies (`ONE_AGENT_GEOIP_MMDB`); none is bundled.
pub struct Mmdb(maxminddb::Reader<Vec<u8>>);

impl std::fmt::Debug for Mmdb {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Mmdb")
    }
}

impl Mmdb {
    /// Reads the database at `path`.
    ///
    /// # Errors
    /// The file cannot be read or is not an MMDB database.
    pub fn open(path: &std::path::Path) -> Result<Self, String> {
        maxminddb::Reader::open_readfile(path)
            .map(Self)
            .map_err(|e| e.to_string())
    }
}

impl Geo for Mmdb {
    fn country(&self, ip: IpAddr) -> Option<String> {
        let found = self.0.lookup(ip).ok()?;
        let record: maxminddb::geoip2::Country<'_> = found.decode().ok()??;
        record
            .country
            .iso_code
            .filter(|c| c.len() == 2 && c.bytes().all(|b| b.is_ascii_alphabetic()))
            .map(str::to_ascii_uppercase)
    }
}

/// One workload's host in one minute.
#[derive(Debug, Default)]
struct HostMinute {
    /// Requests per slot per status class (`1xx` to `5xx`).
    requests: [[u64; 5]; SLOTS],
    bytes: [u64; SLOTS],
    upstream_errors: [u64; SLOTS],
    latency: [u64; BUCKETS_MS.len() + 1],
    /// Counts per key, per [`TopKind`] (path, referrer, country).
    keys: [HashMap<String, u64>; 3],
}

impl HostMinute {
    fn total(&self) -> u64 {
        self.requests.iter().flatten().sum()
    }

    fn count(&mut self, kind: TopKind, key: &str) {
        let i = kind_index(kind);
        let keys = &mut self.keys[i];
        if let Some(n) = keys.get_mut(key) {
            *n += 1;
        } else if keys.len() < MAX_DISTINCT[i] {
            keys.insert(cut_key(key).to_owned(), 1);
        } else {
            *keys.entry(OTHER_KEY.to_owned()).or_default() += 1;
        }
    }
}

const fn kind_index(kind: TopKind) -> usize {
    match kind {
        TopKind::Path => 0,
        TopKind::Referrer => 1,
        TopKind::Country => 2,
    }
}

#[derive(Debug, Default)]
struct State {
    /// Unshipped minutes (their start, ms) and their workloads' hosts.
    minutes: BTreeMap<u64, BTreeMap<(String, String), HostMinute>>,
    /// The start of the first minute not shipped yet: older lines are late.
    open_from: u64,
    /// Lines dropped since the last minute shipped: late, or past [`MAX_HOSTS`].
    dropped: u64,
}

/// The node's traffic, minute by minute.
pub struct Traffic {
    geo: Option<Arc<dyn Geo>>,
    state: Mutex<State>,
}

impl std::fmt::Debug for Traffic {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Traffic")
            .field("geo", &self.geo.is_some())
            .finish_non_exhaustive()
    }
}

/// The workload a route id names (`<environment>/<resource>/<route>`, with what follows for a
/// certificate One holds); `None` for the edge's own answers.
fn scope_of(route: &str) -> Option<String> {
    let mut parts = route.splitn(3, '/');
    let (environment, resource, rest) = (parts.next()?, parts.next()?, parts.next()?);
    (!environment.is_empty() && !resource.is_empty() && !rest.is_empty())
        .then(|| format!("{environment}/{resource}"))
}

fn bucket_of(ms: u64) -> usize {
    BUCKETS_MS
        .iter()
        .position(|bound| ms <= *bound)
        .unwrap_or(BUCKETS_MS.len())
}

#[expect(
    clippy::cast_precision_loss,
    reason = "counts far below 2^52 per minute; a metric is a float"
)]
const fn float(n: u64) -> f64 {
    n as f64
}

/// The `q` quantile of `histogram` (ms): linear inside the bucket its rank falls in; the last
/// bucket answers its lower bound.
fn quantile(histogram: &[u64], q: f64) -> f64 {
    let n: u64 = histogram.iter().sum();
    if n == 0 {
        return 0.0;
    }
    let rank = (q * float(n)).ceil().max(1.0);
    let mut below = 0.0;
    for (i, &count) in histogram.iter().enumerate() {
        let through = below + float(count);
        if count > 0 && through >= rank {
            let lower = if i == 0 {
                0.0
            } else {
                float(BUCKETS_MS[i - 1])
            };
            let Some(&upper) = BUCKETS_MS.get(i) else {
                return lower;
            };
            return lower + (float(upper) - lower) * (rank - below) / float(count);
        }
        below = through;
    }
    float(BUCKETS_MS[BUCKETS_MS.len() - 1])
}

/// A minute of per-slot counts as a rate per second: the minute's mean, the slots' lowest,
/// highest and last.
fn rate(at_ms: u64, name: &str, labels: BTreeMap<String, String>, slots: [u64; SLOTS]) -> Sample {
    let seconds = float(SLOT_MS / 1_000);
    let rates = slots.map(|n| float(n) / seconds);
    Sample {
        at_ms,
        name: name.to_owned(),
        subject: String::new(),
        value: float(slots.iter().sum()) / 60.0,
        labels,
        minute: Some(Minute {
            min: rates.iter().copied().fold(f64::INFINITY, f64::min),
            max: rates.iter().copied().fold(0.0, f64::max),
            last: rates[SLOTS - 1],
            count: 6,
        }),
    }
}

impl Traffic {
    /// No traffic yet; countries only with `geo`.
    #[must_use]
    pub fn new(geo: Option<Arc<dyn Geo>>) -> Self {
        Self {
            geo,
            state: Mutex::new(State::default()),
        }
    }

    /// Counts one access line in its minute.
    pub fn record(&self, line: &AccessLine) {
        let Some(scope) = scope_of(&line.route) else {
            return;
        };
        if !(100..=599).contains(&line.status) || line.host.is_empty() {
            return;
        }
        let country = self.geo.as_ref().map(|geo| {
            line.client
                .parse::<IpAddr>()
                .ok()
                .and_then(|ip| geo.country(ip))
                .unwrap_or_else(|| "??".to_owned())
        });
        let minute = line.at_ms - line.at_ms % 60_000;
        let slot = usize::try_from((line.at_ms % 60_000) / SLOT_MS).unwrap_or(0);
        let class = usize::from(line.status / 100 - 1);
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if minute < state.open_from {
            state.dropped += 1;
            return;
        }
        let hosts = state.minutes.entry(minute).or_default();
        let key = (scope, line.host.clone());
        if !hosts.contains_key(&key) && hosts.len() >= MAX_HOSTS {
            state.dropped += 1;
            return;
        }
        let m = hosts.entry(key).or_default();
        m.requests[slot][class] += 1;
        m.bytes[slot] += line.bytes;
        if UPSTREAM_ERRORS.contains(&line.status) {
            m.upstream_errors[slot] += 1;
        }
        m.latency[bucket_of(line.duration_ms)] += 1;
        m.count(TopKind::Path, &normalise_path(&line.path));
        if !line.referrer.is_empty() && line.referrer != line.host {
            m.count(TopKind::Referrer, &line.referrer);
        }
        if let Some(country) = country {
            m.count(TopKind::Country, &country);
        }
    }

    /// The minutes finished [`SHIP_AFTER_MS`] before `now_ms`, as samples and top counts; they
    /// are forgotten, and later lines of them are dropped.
    pub fn finished(&self, now_ms: u64) -> (Vec<Sample>, Vec<TrafficCount>) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let mut samples = Vec::new();
        let mut counts = Vec::new();
        // Every minute that ended SHIP_AFTER_MS ago is closed, whether it saw lines or not.
        let closed = now_ms.saturating_sub(SHIP_AFTER_MS);
        let open_from = state.open_from.max(closed - closed % 60_000);
        state.open_from = open_from;
        while let Some(entry) = state.minutes.first_entry() {
            let minute = *entry.key();
            if minute >= open_from {
                break;
            }
            let hosts = entry.remove();
            for ((scope, host), m) in hosts {
                ship(minute, &scope, &host, &m, &mut samples, &mut counts);
            }
        }
        if state.dropped > 0 && !samples.is_empty() {
            tracing::debug!(
                dropped = state.dropped,
                "edge: access lines left out of the traffic minutes (late, or too many hosts)"
            );
            state.dropped = 0;
        }
        (samples, counts)
    }
}

/// One workload's host's minute as samples and top counts.
fn ship(
    minute: u64,
    scope: &str,
    host: &str,
    m: &HostMinute,
    samples: &mut Vec<Sample>,
    counts: &mut Vec<TrafficCount>,
) {
    if m.total() == 0 {
        return;
    }
    let labels = |extra: Option<(&str, &str)>| {
        let mut labels = BTreeMap::from([
            ("scope".to_owned(), scope.to_owned()),
            ("host".to_owned(), host.to_owned()),
        ]);
        if let Some((k, v)) = extra {
            labels.insert(k.to_owned(), v.to_owned());
        }
        labels
    };
    for (class, name) in ["1xx", "2xx", "3xx", "4xx", "5xx"].into_iter().enumerate() {
        let slots: [u64; SLOTS] = std::array::from_fn(|s| m.requests[s][class]);
        if slots.iter().sum::<u64>() > 0 {
            samples.push(rate(
                minute,
                "edge_requests_rate",
                labels(Some(("status_class", name))),
                slots,
            ));
        }
    }
    samples.push(rate(minute, "edge_bytes_out_rate", labels(None), m.bytes));
    samples.push(rate(
        minute,
        "edge_upstream_errors_rate",
        labels(None),
        m.upstream_errors,
    ));
    for (q, name) in QUANTILES {
        let v = quantile(&m.latency, q);
        samples.push(Sample {
            at_ms: minute,
            name: "edge_latency_ms".to_owned(),
            subject: String::new(),
            value: v,
            labels: labels(Some(("q", name))),
            minute: Some(Minute {
                min: v,
                max: v,
                last: v,
                count: 1,
            }),
        });
    }
    for kind in TopKind::ALL {
        let mut top: Vec<(&String, &u64)> = m.keys[kind_index(kind)].iter().collect();
        top.sort_by(|a, b| b.1.cmp(a.1).then_with(|| a.0.cmp(b.0)));
        counts.extend(
            top.into_iter()
                .take(kind.kept())
                .map(|(key, n)| TrafficCount {
                    at_ms: minute,
                    scope: scope.to_owned(),
                    host: host.to_owned(),
                    kind: kind.as_str().to_owned(),
                    key: key.clone(),
                    count: *n,
                }),
        );
    }
}

/// Ships each finished minute every 10 s while the policy says to send metrics, until `cancel`.
pub async fn ship_loop(
    traffic: Arc<Traffic>,
    outbox: Arc<crate::link::Outbox>,
    policy: Arc<crate::policy::Policy>,
    cancel: tokio_util::sync::CancellationToken,
) {
    loop {
        tokio::select! {
            () = cancel.cancelled() => return,
            () = tokio::time::sleep(std::time::Duration::from_millis(SLOT_MS)) => {}
        }
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX));
        let (samples, counts) = traffic.finished(now);
        if policy.current().metrics {
            outbox.metrics(samples);
            outbox.traffic(counts);
        }
    }
}

#[cfg(test)]
mod tests;
