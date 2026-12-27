//! Host probes (spec 025 decision 17a): every [`EVERY_MS`] the agent reads its host and sends the
//! readings to One as one `probes` event. One debounces them
//! ([`ever_one_node_proto::probe::debounce`]); the agent only reports.
//!
//! - **disk** and **inodes**: free space and free inodes where the engine keeps its data.
//! - **clock**: the host clock against One's (learnt at `welcome`).
//! - **dns**: One's host name resolves, over IPv4 and IPv6 (IPv6 alone is not required).
//! - **engine**: the container engine answers `GET /version` within two seconds, when the host
//!   has one.
//!
//! Disk health (SMART and `NVMe` logs) needs tools the agent does not ship; reachability of One is
//! the link itself (a reading that cannot be sent is the link being down).
//!
//! The same loop re-reads the host's facts and sends them (`facts` event) when they changed, so
//! a node target's capabilities follow a change on the host within one probe interval
//! (A-H04-12) without waiting for the next link.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use ever_one_node_proto::doctor::{MAX_OFFSET_FAIL_MS, MAX_OFFSET_WARN_MS, Status};
use ever_one_node_proto::frame::Event;
use ever_one_node_proto::probe::{
    CLOCK, DISK, DNS, ENGINE, EVENT, EVERY_MS, INODES, Reading, Readings,
};
use serde_json::json;
use tokio_util::sync::CancellationToken;

use crate::facts::{FactsSource, Probe};
use crate::link::Runtime;

/// Free space below which `disk` warns (MiB), and the share of the disk.
pub const DISK_WARN_MIB: u64 = 5 * 1024;
/// Free space below which `disk` fails (MiB).
pub const DISK_FAIL_MIB: u64 = 1024;
/// Free inodes below which `inodes` warns, and fails, in percent.
pub const INODES_WARN_PERCENT: u64 = 10;
/// See [`INODES_WARN_PERCENT`].
pub const INODES_FAIL_PERCENT: u64 = 2;

/// Where the engine keeps its data (`/var/lib/docker`, else `/var/lib`, else `/`).
/// Where the engine keeps its data (the disk the prune watches too).
pub(crate) fn data_dir(probe: &Probe) -> PathBuf {
    ["var/lib/docker", "var/lib", ""]
        .iter()
        .map(|p| probe.root.join(p))
        .find(|p| p.exists())
        .unwrap_or_else(|| probe.root.clone())
}

/// `disk` from `(total, free)` MiB.
#[must_use]
pub fn disk(space: Option<(u64, u64)>) -> Reading {
    let Some((total, free)) = space else {
        return Reading::new(DISK, Status::Pass, json!({ "measured": false }));
    };
    let status = if free < DISK_FAIL_MIB || free.saturating_mul(50) < total {
        Status::Fail
    } else if free < DISK_WARN_MIB || free.saturating_mul(10) < total {
        Status::Warn
    } else {
        Status::Pass
    };
    Reading::new(
        DISK,
        status,
        json!({ "free_mib": free, "total_mib": total }),
    )
}

/// `inodes` from `(total, free)` inodes.
#[must_use]
pub fn inodes(counts: Option<(u64, u64)>) -> Reading {
    let Some((total, free)) = counts.filter(|(total, _)| *total > 0) else {
        // Some file systems (btrfs) have no fixed inode count.
        return Reading::new(INODES, Status::Pass, json!({ "measured": false }));
    };
    let percent = free.saturating_mul(100) / total;
    let status = if percent < INODES_FAIL_PERCENT {
        Status::Fail
    } else if percent < INODES_WARN_PERCENT {
        Status::Warn
    } else {
        Status::Pass
    };
    Reading::new(INODES, status, json!({ "free": free, "total": total }))
}

/// `clock` from the offset to One's clock (`None` before the first `welcome`).
#[must_use]
pub fn clock(offset_ms: Option<i64>) -> Reading {
    let Some(offset) = offset_ms else {
        return Reading::new(CLOCK, Status::Pass, json!({ "measured": false }));
    };
    let status = match offset.unsigned_abs() {
        o if o > MAX_OFFSET_FAIL_MS.unsigned_abs() => Status::Fail,
        o if o > MAX_OFFSET_WARN_MS.unsigned_abs() => Status::Warn,
        _ => Status::Pass,
    };
    Reading::new(CLOCK, status, json!({ "offset_ms": offset }))
}

/// The host part of One's URL (none for an address literal: nothing to resolve).
fn host_of(url: &str) -> Option<String> {
    let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
    let authority = rest.split(['/', '?', '#']).next()?;
    let authority = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    if authority.starts_with('[') {
        return None;
    }
    let host = authority.split(':').next()?;
    (!host.is_empty() && host.parse::<std::net::IpAddr>().is_err()).then(|| host.to_owned())
}

/// `dns`: whether One's host name resolves, by address family.
pub async fn dns(url: &str) -> Reading {
    let Some(host) = host_of(url) else {
        return Reading::new(DNS, Status::Pass, json!({ "measured": false }));
    };
    let lookup = tokio::time::timeout(
        Duration::from_secs(3),
        tokio::net::lookup_host((host.as_str(), 443)),
    )
    .await;
    let addresses: Vec<std::net::SocketAddr> = match lookup {
        Ok(Ok(found)) => found.collect(),
        _ => Vec::new(),
    };
    let v4 = addresses.iter().any(std::net::SocketAddr::is_ipv4);
    let v6 = addresses.iter().any(std::net::SocketAddr::is_ipv6);
    let status = if v4 || v6 { Status::Pass } else { Status::Fail };
    Reading::new(DNS, status, json!({ "host": host, "ipv4": v4, "ipv6": v6 }))
}

/// `engine`: the engine answers, when the host has a socket for one.
pub async fn engine(socket: &Path) -> Reading {
    if !socket.exists() {
        return Reading::new(ENGINE, Status::Pass, json!({ "present": false }));
    }
    let started = std::time::Instant::now();
    match crate::facts::engine(socket).await {
        Some(found) => Reading::new(
            ENGINE,
            Status::Pass,
            json!({
                "present": true,
                "version": found.version,
                "answered_ms": u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
            }),
        ),
        None => Reading::new(
            ENGINE,
            Status::Fail,
            json!({ "present": true, "answered": false }),
        ),
    }
}

/// Every probe's reading, now.
pub async fn read(probe: &Probe, url: &str, offset_ms: Option<i64>) -> Readings {
    let dir = data_dir(probe);
    Readings {
        readings: vec![
            disk(crate::facts::space(&dir)),
            inodes(crate::facts::inodes(&dir)),
            clock(offset_ms),
            dns(url).await,
            engine(&probe.engine_socket).await,
        ],
    }
}

/// Probes the host every [`EVERY_MS`] and queues the readings for One until `cancel` fires. A
/// reading that finds the queue full is left out: the next one follows. `facts` is what the
/// link's `hello` reports (`connect.rs`, `node_facts`: the host's, the volumes it can hold and
/// what it builds): a change is sent whole, so it never drops a capability the node has.
pub async fn run(
    probe: Probe,
    facts: Arc<dyn FactsSource>,
    url: String,
    runtime: Arc<Runtime>,
    cancel: CancellationToken,
) {
    let mut tick = tokio::time::interval(Duration::from_millis(EVERY_MS));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // What `hello` sent is what One has; a change after that is sent on its own.
    let mut sent: Option<serde_json::Value> = None;
    loop {
        tokio::select! {
            _ = tick.tick() => {}
            () = cancel.cancelled() => return,
        }
        let now = serde_json::to_value(facts.facts().await).unwrap_or_default();
        if sent.as_ref().is_some_and(|before| *before != now) {
            let _ = runtime.outbox().event(Event {
                kind: Event::FACTS.to_owned(),
                at_ms: runtime.now_ms(),
                task: None,
                data: now.clone(),
            });
        }
        sent = Some(now);
        let readings = read(&probe, &url, runtime.clock_offset()).await;
        let _ = runtime.outbox().event(Event {
            kind: EVENT.to_owned(),
            at_ms: runtime.now_ms(),
            task: None,
            data: serde_json::to_value(readings).unwrap_or_default(),
        });
    }
}

#[cfg(test)]
mod tests {
    use ever_one_node_proto::doctor::Status;

    use super::{clock, disk, host_of, inodes};

    /// A node keeps its `build` capability and its volume drivers when its host's facts change: the
    /// change is sent with what the node builds and the volumes it can hold, as `hello` sent them
    /// (`connect::link_facts`). Reading the host alone, the first change the loop saw (on a real
    /// host, free disk space within a probe interval or two of linking) would send facts without
    /// `extra.build` and `extra.volumes`, and the target would lose both until the agent linked
    /// again.
    #[tokio::test(start_paused = true)]
    async fn a_change_of_facts_is_sent_with_what_the_node_builds_and_holds() {
        use std::sync::Arc;
        use std::time::Duration;

        use ever_one_node_proto::Frame;
        use ever_one_node_proto::frame::Event;

        let dir = std::env::temp_dir().join(format!("ever-one-probes-{}", ulid::Ulid::new()));
        let kernel = dir.join("proc/sys/kernel/osrelease");
        std::fs::create_dir_all(kernel.parent().unwrap()).unwrap();
        std::fs::write(&kernel, "6.8.0\n").unwrap();
        let mut probe = crate::facts::Probe::at(&dir);
        probe.engine_socket = dir.join("no-engine.sock");
        let build = serde_json::json!({ "engine": "buildkit", "slots": 2, "rootless": false });
        let volumes = ever_one_node_proto::volume::VolumeFacts {
            drivers: vec![ever_one_node_proto::volume::NodeDriver::Dir],
            ..Default::default()
        };
        // An engine given in this process, as the end-to-end tests' agents have: the probe reads
        // no engine here.
        let facts = crate::connect::link_facts(
            probe.clone(),
            true,
            Some(volumes.clone()),
            Some(build.clone()),
        );
        let outbox = Arc::new(crate::link::Outbox::new());
        let runtime = crate::link::Runtime::new(crate::link::Handlers::new(), outbox.clone());
        let cancel = tokio_util::sync::CancellationToken::new();
        let task = tokio::spawn(super::run(
            probe,
            facts,
            "http://127.0.0.1:9".into(),
            runtime,
            cancel.clone(),
        ));
        let mut control = outbox.control_rx.lock().await;
        // The first tick reads the facts, then the probes.
        loop {
            if let Some(Frame::Event(e)) = control.recv().await
                && e.kind == super::EVENT
            {
                break;
            }
        }
        std::fs::write(&kernel, "6.9.0\n").unwrap();
        let sent = loop {
            let frame = tokio::time::timeout(Duration::from_mins(1), control.recv())
                .await
                .expect("a facts event within a minute");
            if let Some(Frame::Event(e)) = frame
                && e.kind == Event::FACTS
            {
                break e.data;
            }
        };
        assert_eq!(
            (
                sent["kernel"].as_str(),
                sent["extra"].get("build"),
                sent["extra"].get("volumes")
            ),
            (
                Some("6.9.0"),
                Some(&build),
                Some(&serde_json::to_value(&volumes).unwrap())
            ),
            "(the host's change, what the node builds, the volumes it can hold)"
        );
        drop(control);
        cancel.cancel();
        task.await.unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn disk_and_inodes_warn_then_fail_as_they_fill() {
        assert_eq!(disk(Some((100_000, 50_000))).status, Status::Pass);
        assert_eq!(
            disk(Some((100_000, 4_000))).status,
            Status::Warn,
            "under 5 GiB"
        );
        assert_eq!(
            disk(Some((1_000_000, 90_000))).status,
            Status::Warn,
            "under 10 %"
        );
        assert_eq!(
            disk(Some((100_000, 900))).status,
            Status::Fail,
            "under 1 GiB"
        );
        assert_eq!(
            disk(Some((10_000_000, 150_000))).status,
            Status::Fail,
            "under 2 %"
        );
        assert_eq!(
            disk(None).status,
            Status::Pass,
            "not measured is not a finding"
        );
        assert_eq!(inodes(Some((1_000, 500))).status, Status::Pass);
        assert_eq!(inodes(Some((1_000, 50))).status, Status::Warn);
        assert_eq!(inodes(Some((1_000, 10))).status, Status::Fail);
        assert_eq!(
            inodes(Some((0, 0))).status,
            Status::Pass,
            "no fixed inode count"
        );
    }

    #[test]
    fn the_clock_warns_after_two_seconds_and_fails_after_a_minute() {
        assert_eq!(clock(Some(500)).status, Status::Pass);
        assert_eq!(clock(Some(-3_000)).status, Status::Warn);
        assert_eq!(clock(Some(61_000)).status, Status::Fail);
        assert_eq!(clock(None).status, Status::Pass);
    }

    #[test]
    fn only_a_host_name_is_resolved() {
        assert_eq!(
            host_of("https://one.example:8443/x").as_deref(),
            Some("one.example")
        );
        assert_eq!(host_of("http://127.0.0.1:8080"), None);
        assert_eq!(host_of("http://[::1]:8080"), None);
    }

    #[tokio::test]
    async fn an_address_literal_and_a_missing_engine_are_not_findings() {
        assert_eq!(super::dns("http://127.0.0.1:1").await.status, Status::Pass);
        let missing = std::env::temp_dir().join("ever-one-no-engine.sock");
        assert_eq!(super::engine(&missing).await.status, Status::Pass);
        // Known-bad control: a name that cannot resolve fails.
        assert_eq!(
            super::dns("https://no-such-host.invalid").await.status,
            Status::Fail
        );
    }
}
