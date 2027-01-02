use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ever_one_node_proto::command::{Command, Outcome};
use ever_one_node_proto::frame::Sample;
use serde_json::json;

use super::{
    Collector, Files, MetricsRing, Ring, Target, cpu_count, cpu_times, disk_bytes, io_bytes, load1,
    memory, net_bytes, pressure,
};
use crate::link::CommandHandler as _;

const STAT: &str = "cpu  100 0 100 700 100 0 0 0 0 0\ncpu0 50 0 50 350 50 0 0 0 0 0\ncpu1 50 0 50 350 50 0 0 0 0 0\nintr 1\n";
const MEMINFO: &str = "MemTotal:       16000 kB\nMemFree:         1000 kB\nMemAvailable:   12000 kB\nSwapTotal:       2000 kB\nSwapFree:        1500 kB\n";
const NET: &str = "Inter-|   Receive\n face |bytes    packets\n    lo: 999 1 0 0 0 0 0 0 999 1 0 0 0 0 0 0\n  eth0: 1000 10 0 0 0 0 0 0 4000 20 0 0 0 0 0 0\n";
const DISKS: &str = "   8       0 sda 10 0 100 0 20 0 200 0 0 0 0\n   8       1 sda1 10 0 100 0 20 0 200 0 0 0 0\n 259       0 nvme0n1 1 0 10 0 2 0 20 0 0 0 0\n 259       1 nvme0n1p1 1 0 10 0 2 0 20 0 0 0 0\n   7       0 loop0 1 0 10 0 1 0 10 0 0 0 0\n";
const PRESSURE: &str = "some avg10=1.50 avg60=1.00 avg300=0.50 total=1\nfull avg10=0.00 avg60=0.00 avg300=0.00 total=0\n";

#[test]
fn the_hosts_files_parse() {
    assert_eq!(cpu_times(STAT), Some((200, 1000)));
    assert_eq!(cpu_count(STAT), 2);
    assert_eq!(
        memory(MEMINFO),
        Some((16_000 * 1024, 4_000 * 1024, 500 * 1024))
    );
    assert_eq!(load1("0.42 0.30 0.20 1/100 42\n"), Some(0.42));
    assert_eq!(net_bytes(NET), (1000, 4000), "loopback left out");
    assert_eq!(
        disk_bytes(DISKS),
        ((100 + 10) * 512, (200 + 20) * 512),
        "whole disks only"
    );
    assert_eq!(pressure(PRESSURE), Some(1.5));
    assert_eq!(
        io_bytes("8:0 rbytes=100 wbytes=200 rios=1 wios=2\n259:0 rbytes=1 wbytes=2\n"),
        (101, 202)
    );
}

/// Files in memory, changed between readings.
#[derive(Default)]
struct Map(Mutex<BTreeMap<String, String>>);

impl Map {
    fn set(&self, path: &str, text: &str) {
        self.0.lock().unwrap().insert(path.into(), text.into());
    }
}

impl Files for Map {
    fn read(&self, path: &str) -> Option<String> {
        self.0.lock().unwrap().get(path).cloned()
    }
}

fn value(points: &[Sample], name: &str) -> Option<f64> {
    points.iter().find(|p| p.name == name).map(|p| p.value)
}

#[test]
fn two_readings_make_rates_and_a_containers_series_carry_its_workload() {
    let files = Map::default();
    let dir = "/sys/fs/cgroup/system.slice/docker-c1.scope";
    let set = |stat: &str, net: &str, usage: u64, throttled: u64, rbytes: u64| {
        files.set("/proc/stat", stat);
        files.set("/proc/meminfo", MEMINFO);
        files.set("/proc/loadavg", "0.5 0.4 0.3 1/1 1");
        files.set("/proc/net/dev", net);
        files.set("/proc/pressure/cpu", PRESSURE);
        files.set(
            &format!("{dir}/cpu.stat"),
            &format!("usage_usec {usage}\nthrottled_usec {throttled}\n"),
        );
        files.set(&format!("{dir}/memory.current"), "1048576\n");
        files.set(&format!("{dir}/memory.max"), "max\n");
        files.set(&format!("{dir}/memory.events"), "oom 0\noom_kill 2\n");
        files.set(
            &format!("{dir}/io.stat"),
            &format!("8:0 rbytes={rbytes} wbytes=0\n"),
        );
        files.set(&format!("{dir}/pids.current"), "7\n");
    };
    let target = Target {
        id: "c1".into(),
        labels: BTreeMap::from([
            ("scope".to_owned(), "env_1/res_1".to_owned()),
            ("process".to_owned(), "web".to_owned()),
            ("replica".to_owned(), "0".to_owned()),
        ]),
        metrics: None,
    };
    let mut collector = Collector::new();
    set(STAT, NET, 1_000_000, 0, 0);
    let first = collector.read(
        &files,
        std::slice::from_ref(&target),
        1_000,
        Duration::from_secs(10),
    );
    assert!(
        value(&first, "node_cpu_percent").is_none(),
        "a rate needs two readings"
    );
    assert_eq!(value(&first, "node_load1"), Some(0.5));
    assert_eq!(value(&first, "proc_pids"), Some(7.0));
    assert!(
        value(&first, "proc_memory_limit_bytes").is_none(),
        "max is no limit"
    );
    let busier = "cpu  300 0 300 900 100 0 0 0 0 0\ncpu0 1\ncpu1 1\n";
    let more = NET.replace("1000 10", "21000 10");
    set(busier, &more, 6_000_000, 1_000_000, 50_000);
    let second = collector.read(
        &files,
        std::slice::from_ref(&target),
        11_000,
        Duration::from_secs(10),
    );
    // busy 200 → 600 of total 1000 → 1600: 400 / 600.
    let cpu = value(&second, "node_cpu_percent").unwrap();
    assert!((cpu - 66.666).abs() < 0.01, "{cpu}");
    assert_eq!(value(&second, "node_net_rx_bytes_rate"), Some(2000.0));
    // 5 s of CPU in 10 s: half a core, a quarter of two CPUs; 1 s throttled: 10 %.
    assert_eq!(value(&second, "proc_cpu_cores"), Some(0.5));
    assert_eq!(value(&second, "proc_cpu_percent"), Some(25.0));
    assert_eq!(value(&second, "proc_cpu_throttled_percent"), Some(10.0));
    assert_eq!(value(&second, "proc_disk_read_bytes_rate"), Some(5000.0));
    assert_eq!(value(&second, "proc_oom_kills_total"), Some(2.0));
    let memory = second
        .iter()
        .find(|p| p.name == "proc_memory_bytes")
        .unwrap();
    assert_eq!(memory.subject, "c1");
    assert_eq!(memory.labels["scope"], "env_1/res_1");
    assert_eq!(memory.labels["process"], "web");
    // Every name is in the catalogue One keeps.
    for p in &second {
        assert!(
            ever_one_metrics_api::catalogue::SERIES
                .iter()
                .any(|s| s.name == p.name),
            "{} is not a catalogued series",
            p.name
        );
    }
}

fn sample(at_ms: u64, value: f64) -> Sample {
    Sample {
        at_ms,
        name: "proc_cpu_percent".into(),
        subject: "c1".into(),
        value,
        labels: BTreeMap::new(),
        minute: None,
    }
}

#[test]
fn a_minute_sums_up_its_ten_second_points() {
    let mut ring = Ring::new();
    for (n, v) in [10.0, 20.0, 30.0, 40.0, 50.0, 60.0, 99.0]
        .into_iter()
        .enumerate()
    {
        let at = 60_000 + u64::try_from(n).unwrap() * 10_000;
        ring.push(vec![sample(at, v)]);
    }
    let minute = ring.minute(60_000);
    assert_eq!(minute.len(), 1);
    let m = &minute[0];
    assert_eq!(m.at_ms, 60_000);
    assert!(
        (m.value - 35.0).abs() < 1e-9,
        "the mean of the minute's six points: {}",
        m.value
    );
    let agg = m.minute.unwrap();
    assert_eq!(
        (agg.min, agg.max, agg.last, agg.count),
        (10.0, 60.0, 60.0, 6)
    );
    assert!(ring.minute(0).is_empty(), "no points, no sample");
    assert_eq!(
        ring.points(Some("proc_cpu_percent"), None, 100_000).len(),
        3,
        "the points at 100, 110 and 120 s"
    );
    assert_eq!(
        ring.points(Some("node_load1"), None, 0),
        [] as [ever_one_node_proto::frame::Sample; 0]
    );
}

#[test]
fn the_ring_keeps_an_hour() {
    let mut ring = Ring::new();
    for n in 0..400_u64 {
        ring.push(vec![sample(n * 10_000, 1.0)]);
    }
    assert_eq!(ring.points(None, None, 0).len(), super::RING);
}

#[tokio::test]
async fn metrics_ring_answers_the_points() {
    let ring = Arc::new(Mutex::new(Ring::new()));
    ring.lock()
        .unwrap()
        .push(vec![sample(1_000, 5.0), sample(11_000, 6.0)]);
    let handler = MetricsRing(ring);
    let command: Command = serde_json::from_value(json!({
        "id": "cmd_1", "key": "k1", "name": "metrics.ring",
        "payload": { "subject": "c1", "since_ms": 5_000 },
    }))
    .unwrap();
    let Outcome::Ok { value } = handler.handle(&command).await else {
        panic!("an answer");
    };
    assert_eq!(value["points"].as_array().unwrap().len(), 1);
    assert_eq!(value["points"][0]["value"], 6.0);
}
