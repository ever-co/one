use std::net::IpAddr;
use std::sync::Arc;

use ever_one_node_proto::frame::{Sample, TrafficCount};

use super::{AccessLine, BUCKETS_MS, Geo, MAX_HOSTS, SHIP_AFTER_MS, Traffic, quantile, scope_of};

const MINUTE: u64 = 1_764_400_000_000 - 1_764_400_000_000 % 60_000;

fn line(at_ms: u64, host: &str, path: &str, status: u16, duration_ms: u64) -> AccessLine {
    AccessLine {
        at_ms,
        route: "env_1/res_1/http".into(),
        host: host.into(),
        method: "GET".into(),
        path: path.into(),
        status,
        bytes: 100,
        duration_ms,
        upstream: "10.0.0.2:8080".into(),
        client: "203.0.113.9".into(),
        referrer: String::new(),
        ua_family: String::new(),
    }
}

fn find<'a>(samples: &'a [Sample], name: &str, label: Option<(&str, &str)>) -> &'a Sample {
    samples
        .iter()
        .find(|s| {
            s.name == name
                && label.is_none_or(|(k, v)| s.labels.get(k).map(String::as_str) == Some(v))
        })
        .unwrap_or_else(|| panic!("{name} {label:?} in {samples:?}"))
}

fn tops<'a>(counts: &'a [TrafficCount], kind: &str) -> Vec<(&'a str, u64)> {
    counts
        .iter()
        .filter(|c| c.kind == kind)
        .map(|c| (c.key.as_str(), c.count))
        .collect()
}

/// A load generator's requests come back as exactly as many requests, bytes and keys.
#[test]
fn a_minute_adds_up_to_what_was_sent() {
    let traffic = Traffic::new(None);
    let mut sent = 0_u64;
    let mut errors = 0_u64;
    let mut upstream = 0_u64;
    // 10,000 requests over the minute, a 5xx in every 20th, a 502 in every 100th.
    for i in 0..10_000_u64 {
        let at = MINUTE + i * 6;
        let status = if i % 100 == 0 {
            upstream += 1;
            errors += 1;
            502
        } else if i % 20 == 0 {
            errors += 1;
            500
        } else {
            200
        };
        let path = format!("/users/{}/posts", i % 37);
        traffic.record(&line(at, "shop.example.com", &path, status, i % 300));
        sent += 1;
    }
    assert!(
        traffic
            .finished(MINUTE + 60_000 + SHIP_AFTER_MS - 1)
            .0
            .is_empty(),
        "not yet"
    );
    let (samples, counts) = traffic.finished(MINUTE + 60_000 + SHIP_AFTER_MS);
    let ok = find(
        &samples,
        "edge_requests_rate",
        Some(("status_class", "2xx")),
    );
    let bad = find(
        &samples,
        "edge_requests_rate",
        Some(("status_class", "5xx")),
    );
    let back = (ok.value + bad.value) * 60.0;
    assert!((back - 10_000.0).abs() < 1e-6, "{back}");
    assert!((bad.value * 60.0 - f64::from(u32::try_from(errors).unwrap())).abs() < 1e-6);
    let minute = ok.minute.unwrap();
    assert_eq!(minute.count, 6);
    assert!(minute.min <= ok.value && ok.value <= minute.max);
    let up = find(&samples, "edge_upstream_errors_rate", None);
    assert!((up.value * 60.0 - f64::from(u32::try_from(upstream).unwrap())).abs() < 1e-6);
    let bytes = find(&samples, "edge_bytes_out_rate", None);
    assert!((bytes.value * 60.0 - 100.0 * f64::from(u32::try_from(sent).unwrap())).abs() < 1e-3);
    for s in &samples {
        assert_eq!(s.at_ms, MINUTE);
        assert_eq!(s.labels["scope"], "env_1/res_1");
        assert_eq!(s.labels["host"], "shop.example.com");
    }
    // Every path is one place: 37 user ids, one path.
    assert_eq!(tops(&counts, "path"), vec![("/users/:id/posts", 10_000)]);
    assert!(tops(&counts, "country").is_empty(), "no GeoIP database");
    assert!(
        traffic.finished(MINUTE + 10 * 60_000).0.is_empty(),
        "shipped once"
    );
}

/// Latency quantiles come from the histogram, within the bucket the rank falls in.
#[test]
fn latency_quantiles_fall_in_their_bucket() {
    let traffic = Traffic::new(None);
    // 1..=1000 ms, once each.
    for ms in 1..=1_000 {
        traffic.record(&line(MINUTE + ms, "a.test", "/", 200, ms));
    }
    let (samples, _) = traffic.finished(MINUTE + 120_000);
    let q = |name| find(&samples, "edge_latency_ms", Some(("q", name))).value;
    let (p50, p95, p99) = (q("p50"), q("p95"), q("p99"));
    assert!((300.0..=500.0).contains(&p50), "{p50}");
    assert!((750.0..=1_000.0).contains(&p95), "{p95}");
    assert!((750.0..=1_000.0).contains(&p99), "{p99}");
    assert!(p50 < p95 && p95 <= p99);
    // An empty histogram, and one past the last bound.
    let mut histogram = [0_u64; BUCKETS_MS.len() + 1];
    assert!(quantile(&histogram, 0.5).abs() < f64::EPSILON);
    histogram[BUCKETS_MS.len()] = 3;
    assert!((quantile(&histogram, 0.99) - 60_000.0).abs() < f64::EPSILON);
}

/// Slots: a burst in the minute's last 10 s is its highest and last rate.
#[test]
fn a_burst_shows_in_the_slots() {
    let traffic = Traffic::new(None);
    for i in 0..50 {
        traffic.record(&line(MINUTE + 55_000 + i, "a.test", "/", 200, 1));
    }
    traffic.record(&line(MINUTE + 1_000, "a.test", "/", 200, 1));
    let (samples, _) = traffic.finished(MINUTE + 120_000);
    let ok = find(
        &samples,
        "edge_requests_rate",
        Some(("status_class", "2xx")),
    );
    let minute = ok.minute.unwrap();
    assert!((minute.max - 5.0).abs() < 1e-9 && (minute.last - 5.0).abs() < 1e-9);
    assert!(minute.min.abs() < 1e-9, "empty slots are zero");
    assert!((ok.value - 51.0 / 60.0).abs() < 1e-9);
}

/// Referrers name other hosts; the top lists keep their sizes and spill into `:other`.
#[test]
fn top_lists_keep_their_sizes() {
    let traffic = Traffic::new(None);
    for i in 0..600_u64 {
        let mut l = line(MINUTE + i, "a.test", &format!("/p{i}/x"), 200, 1);
        l.referrer = format!("site{}.example", i % 30);
        traffic.record(&l);
    }
    let mut own = line(MINUTE + 700, "a.test", "/p0/x", 200, 1);
    own.referrer = "a.test".into();
    traffic.record(&own);
    let (_, counts) = traffic.finished(MINUTE + 120_000);
    let paths = tops(&counts, "path");
    assert_eq!(paths.len(), 50);
    assert_eq!(paths[0], (":other", 100), "past 500 distinct paths");
    assert_eq!(paths[1], ("/p0/x", 2));
    let referrers = tops(&counts, "referrer");
    assert_eq!(referrers.len(), 20);
    assert!(
        referrers
            .iter()
            .all(|(host, n)| host.starts_with("site") && *n == 20)
    );
    assert!(
        !referrers.iter().any(|(host, _)| *host == "a.test"),
        "the host itself is left out"
    );
}

struct Fixed;

impl Geo for Fixed {
    fn country(&self, ip: IpAddr) -> Option<String> {
        match ip.to_string().as_str() {
            "203.0.113.9" => Some("NZ".into()),
            "198.51.100.7" => Some("CA".into()),
            _ => None,
        }
    }
}

/// With a `GeoIP` database, countries are counted; an address it does not know is `??`.
#[test]
fn countries_come_from_the_database() {
    let traffic = Traffic::new(Some(Arc::new(Fixed)));
    for (client, n) in [
        ("203.0.113.9", 3),
        ("198.51.100.7", 2),
        ("192.0.2.1", 1),
        ("not an ip", 1),
    ] {
        for i in 0..n {
            let mut l = line(MINUTE + i, "a.test", "/", 200, 1);
            l.client = client.into();
            traffic.record(&l);
        }
    }
    let (_, counts) = traffic.finished(MINUTE + 120_000);
    assert_eq!(
        tops(&counts, "country"),
        vec![("NZ", 3), ("??", 2), ("CA", 2)]
    );
}

/// The edge's own answers, odd statuses and late lines are left out; hosts are capped.
#[test]
fn what_is_not_counted() {
    assert_eq!(scope_of("env_1/res_1/http").as_deref(), Some("env_1/res_1"));
    assert_eq!(
        scope_of("env_1/res_1/http~crt_1").as_deref(),
        Some("env_1/res_1")
    );
    assert_eq!(scope_of(""), None);
    assert_eq!(scope_of("res_a/http"), None);
    let traffic = Traffic::new(None);
    let mut own = line(MINUTE, "a.test", "/", 404, 1);
    own.route = String::new();
    traffic.record(&own);
    traffic.record(&line(MINUTE, "a.test", "/", 0, 1));
    traffic.record(&line(MINUTE, "", "/", 200, 1));
    assert_eq!(
        traffic.finished(MINUTE + 120_000).0,
        [] as [ever_one_node_proto::frame::Sample; 0]
    );
    traffic.record(&line(MINUTE + 30_000, "a.test", "/", 200, 1));
    assert!(
        traffic.finished(MINUTE + 120_000).0.is_empty(),
        "late: its minute shipped"
    );
    let later = MINUTE + 180_000;
    for i in 0..=MAX_HOSTS {
        traffic.record(&line(later, &format!("h{i}.test"), "/", 200, 1));
    }
    let (samples, _) = traffic.finished(later + 120_000);
    let hosts: std::collections::BTreeSet<&str> =
        samples.iter().map(|s| s.labels["host"].as_str()).collect();
    assert_eq!(hosts.len(), MAX_HOSTS);
}
