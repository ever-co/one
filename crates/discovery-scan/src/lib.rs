//! `ever-one-discovery-scan` — the scan runner (spec 080 / H59 decisions 7, 8, 10).
//!
//! [`StandardScanner`] runs a [`ProbeSet`] against a [`Host`] inside a time budget: each probe
//! as its own task with a timeout, so a slow or failing probe is reported as such and the
//! others' items stand; then the refiners, in order; then [`Inventory::assemble`].
//!
//! [`standard`] is the set a default build carries: one cargo feature per probe family
//! (`engine`, `host`, `web`, `roles`). A binary that wants another family merges its
//! `ProbeSet` into this one; a binary that wants fewer builds without the feature.
//!
//! [`table`] renders an inventory for a terminal (`ever-node inventory`).

#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        reason = "assertions in tests are the point"
    )
)]

mod render;

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use ever_one_discovery_api::inventory::{Inventory, Item, ProbeReport, ProbeStatus};
use ever_one_discovery_api::{Host, ProbeSet, ScanRequest, Scanner};

pub use render::table;

/// The budget of a scan nobody gave a budget.
pub const DEFAULT_BUDGET: Duration = Duration::from_secs(20);

/// The shortest and the longest budget a request may ask for.
pub const BUDGET_BOUNDS: (Duration, Duration) = (Duration::from_secs(1), Duration::from_secs(120));

/// The probe families this build carries, in the order they run, then the refiners.
#[must_use]
pub fn standard() -> ProbeSet {
    #[allow(unused_mut, reason = "empty when every family feature is off")]
    let mut set = ProbeSet::new();
    #[cfg(feature = "engine")]
    {
        set = set.merge(ever_one_probe_engine::probes());
    }
    #[cfg(feature = "host")]
    {
        set = set.merge(ever_one_probe_host::probes());
    }
    #[cfg(feature = "web")]
    {
        set = set.merge(ever_one_probe_web::probes());
    }
    #[cfg(feature = "roles")]
    {
        set = set.merge(ever_one_probe_roles::refiners());
    }
    set
}

/// The host this process scans, from the agent's environment: `ONE_AGENT_HOST_ROOT` (default
/// `/`: the agent runs on the host; the container packaging mounts the host's root read-only
/// and names the mount here) and `ONE_AGENT_ENGINE_SOCKET` (default `/var/run/docker.sock`).
#[must_use]
pub fn host_from_env(env: &BTreeMap<String, String>) -> Host {
    let get = |name: &str| {
        env.get(name)
            .map(|value| value.trim())
            .filter(|value| !value.is_empty())
    };
    let root = get("ONE_AGENT_HOST_ROOT").map_or_else(|| PathBuf::from("/"), PathBuf::from);
    let socket = get("ONE_AGENT_ENGINE_SOCKET")
        .map_or_else(|| PathBuf::from("/var/run/docker.sock"), PathBuf::from);
    Host::at(root).with_engine(socket)
}

/// What says when `host` changed between scans (spec 080): its container engine's event stream, in
/// a build with the `engine` family, on a host with an engine socket. The socket need not be there
/// yet: each attempt to open the stream looks for it, so an engine installed or started after the
/// agent is watched once it is up. `None`: the host is scanned on its schedule only.
#[must_use]
pub fn watch(host: &Host) -> Option<std::sync::Arc<dyn ever_one_discovery_api::Watch>> {
    #[cfg(feature = "engine")]
    {
        let socket = host.engine_socket.as_ref()?;
        Some(std::sync::Arc::new(
            ever_one_probe_engine::EngineEvents::new(socket.clone()),
        ))
    }
    #[cfg(not(feature = "engine"))]
    {
        let _ = host;
        None
    }
}

/// Runs a probe set against one host.
#[derive(Debug, Clone)]
pub struct StandardScanner {
    set: ProbeSet,
    host: Host,
    budget: Duration,
}

impl StandardScanner {
    /// A scanner of `host` with `set` and the default budget.
    #[must_use]
    pub const fn new(set: ProbeSet, host: Host) -> Self {
        Self {
            set,
            host,
            budget: DEFAULT_BUDGET,
        }
    }

    /// The same scanner with another default budget.
    #[must_use]
    pub const fn with_budget(mut self, budget: Duration) -> Self {
        self.budget = budget;
        self
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| {
            u64::try_from(since.as_millis()).unwrap_or(u64::MAX)
        })
}

fn millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

#[async_trait]
impl Scanner for StandardScanner {
    fn probes(&self) -> Vec<String> {
        self.set.ids().into_iter().map(str::to_owned).collect()
    }

    async fn scan(&self, request: &ScanRequest) -> Inventory {
        let scanned_at_ms = now_ms();
        let started = Instant::now();
        let budget = request
            .budget_ms
            .map_or(self.budget, Duration::from_millis)
            .clamp(BUDGET_BOUNDS.0, BUDGET_BOUNDS.1);
        // No single probe may use more than half of the budget, so one slow probe cannot leave
        // the others with nothing.
        let per_probe = (budget / 2).max(Duration::from_millis(500));

        let mut reports: Vec<ProbeReport> = Vec::new();
        let mut items: Vec<Item> = Vec::new();
        for probe in self.set.probes() {
            if !request.wants(probe.id()) {
                continue;
            }
            let mut report = ProbeReport {
                id: probe.id().to_owned(),
                version: probe.version(),
                status: ProbeStatus::Ok,
                items: 0,
                took_ms: 0,
                note: None,
            };
            let remaining = budget.saturating_sub(started.elapsed());
            if remaining.is_zero() {
                report.status = ProbeStatus::TimedOut;
                report.note =
                    Some("the scan's budget was used up before this probe ran".to_owned());
                reports.push(report);
                continue;
            }
            let probe_started = Instant::now();
            let task = {
                let probe = probe.clone();
                let host = self.host.clone();
                tokio::spawn(async move { probe.scan(&host).await })
            };
            let abort = task.abort_handle();
            match tokio::time::timeout(remaining.min(per_probe), task).await {
                Ok(Ok(Ok(mut found))) => {
                    for item in &mut found {
                        if item.probe.is_empty() {
                            probe.id().clone_into(&mut item.probe);
                        }
                    }
                    report.items = u32::try_from(found.len()).unwrap_or(u32::MAX);
                    items.append(&mut found);
                }
                Ok(Ok(Err(skip))) => {
                    // What it reads is there but did not answer: a failure, so nothing it would
                    // have found is taken as gone.
                    report.status = if skip.is_unanswered() {
                        ProbeStatus::Failed
                    } else {
                        ProbeStatus::Skipped
                    };
                    report.note = Some(skip.0);
                }
                Ok(Err(join)) => {
                    report.status = ProbeStatus::Failed;
                    report.note = Some(if join.is_panic() {
                        "the probe stopped unexpectedly".to_owned()
                    } else {
                        "the probe was cancelled".to_owned()
                    });
                }
                Err(_elapsed) => {
                    abort.abort();
                    report.status = ProbeStatus::TimedOut;
                    report.note = Some("the probe did not finish in time".to_owned());
                }
            }
            report.took_ms = millis(probe_started.elapsed());
            reports.push(report);
        }
        for refiner in self.set.refiners() {
            refiner.refine(&mut items);
        }
        Inventory::assemble(scanned_at_ms, millis(started.elapsed()), reports, items)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::Arc;
    use std::time::Duration;

    use async_trait::async_trait;
    use ever_one_discovery_api::inventory::{Item, ProbeStatus, rel};
    use ever_one_discovery_api::{Host, Probe, ProbeSet, Refiner, ScanRequest, Scanner, Skip};

    use super::{StandardScanner, host_from_env};

    struct Finds(&'static str, usize);

    #[async_trait]
    impl Probe for Finds {
        fn id(&self) -> &'static str {
            self.0
        }
        async fn scan(&self, _host: &Host) -> Result<Vec<Item>, Skip> {
            Ok((0..self.1)
                .map(|n| Item::new("unit", &format!("{}-{n}", self.0), "x"))
                .collect())
        }
    }

    struct Absent;

    #[async_trait]
    impl Probe for Absent {
        fn id(&self) -> &'static str {
            "absent"
        }
        async fn scan(&self, _host: &Host) -> Result<Vec<Item>, Skip> {
            Err(Skip::because("nothing of this kind here"))
        }
    }

    struct Slow;

    #[async_trait]
    impl Probe for Slow {
        fn id(&self) -> &'static str {
            "slow"
        }
        async fn scan(&self, _host: &Host) -> Result<Vec<Item>, Skip> {
            tokio::time::sleep(Duration::from_secs(600)).await;
            Ok(vec![Item::new("unit", "never", "never")])
        }
    }

    struct Panics;

    #[async_trait]
    impl Probe for Panics {
        fn id(&self) -> &'static str {
            "panics"
        }
        async fn scan(&self, _host: &Host) -> Result<Vec<Item>, Skip> {
            panic!("a probe with a bug");
        }
    }

    struct LinkAll;

    impl Refiner for LinkAll {
        fn id(&self) -> &'static str {
            "link-all"
        }
        fn refine(&self, items: &mut Vec<Item>) {
            let first = items.first().map(|item| item.key.clone());
            if let Some(first) = first {
                for item in items.iter_mut().skip(1) {
                    item.add_link(rel::PART_OF, first.clone());
                }
            }
        }
    }

    fn scanner(set: ProbeSet) -> StandardScanner {
        StandardScanner::new(set, Host::at("/nonexistent")).with_budget(Duration::from_mins(1))
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn every_probe_is_reported_and_one_bad_probe_does_not_spoil_the_scan() {
        let set = ProbeSet::new()
            .with(Arc::new(Finds("a", 2)))
            .with(Arc::new(Absent))
            .with(Arc::new(Panics))
            .with(Arc::new(Slow))
            .with(Arc::new(Finds("b", 1)))
            .refined_by(Arc::new(LinkAll));
        // The slow probe gets half the budget. A scan that took much longer ran on a machine that
        // stood still, and is made once more with a longer budget.
        let (mut scanner, mut budget_ms) = (scanner(set), 2_000);
        scanner = scanner.with_budget(Duration::from_millis(budget_ms));
        let mut inventory = scanner.scan(&ScanRequest::default()).await;
        if inventory.took_ms > budget_ms * 3 / 4 {
            budget_ms = 60_000;
            scanner = scanner.with_budget(Duration::from_millis(budget_ms));
            inventory = scanner.scan(&ScanRequest::default()).await;
        }
        let status: Vec<_> = inventory
            .probes
            .iter()
            .map(|r| (r.id.as_str(), r.status, r.items))
            .collect();
        assert_eq!(
            status,
            vec![
                ("a", ProbeStatus::Ok, 2),
                ("absent", ProbeStatus::Skipped, 0),
                ("panics", ProbeStatus::Failed, 0),
                ("slow", ProbeStatus::TimedOut, 0),
                ("b", ProbeStatus::Ok, 1),
            ]
        );
        assert_eq!(inventory.items.len(), 3, "the items of the probes that ran");
        assert!(
            inventory
                .items
                .iter()
                .all(|item| !item.fingerprint.is_empty())
        );
        assert_eq!(inventory.item("unit:a-0").unwrap().probe, "a");
        // The refiner ran over every probe's items together.
        assert_eq!(inventory.item("unit:b-0").unwrap().links.len(), 1);
        assert!(
            inventory.took_ms < budget_ms * 3 / 4,
            "the slow probe got half the budget, not all of it"
        );
        assert!(inventory.clone().validate().is_ok());
    }

    struct Unanswered;

    #[async_trait]
    impl Probe for Unanswered {
        fn id(&self) -> &'static str {
            "unanswered"
        }
        async fn scan(&self, _host: &Host) -> Result<Vec<Item>, Skip> {
            Err(Skip::unanswered("it is there and did not answer"))
        }
    }

    /// A probe whose source is at this place but did not answer is reported failed, with its
    /// reason; one whose source is not here is skipped.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_probe_whose_source_is_there_but_did_not_answer_failed() {
        let set = ProbeSet::new()
            .with(Arc::new(Unanswered))
            .with(Arc::new(Absent));
        let inventory = scanner(set).scan(&ScanRequest::default()).await;
        let status: Vec<_> = inventory
            .probes
            .iter()
            .map(|r| (r.id.as_str(), r.status, r.note.as_deref()))
            .collect();
        assert_eq!(
            status,
            vec![
                (
                    "unanswered",
                    ProbeStatus::Failed,
                    Some("it is there and did not answer")
                ),
                (
                    "absent",
                    ProbeStatus::Skipped,
                    Some("nothing of this kind here")
                ),
            ]
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_request_can_name_probes_and_a_budget() {
        let set = ProbeSet::new()
            .with(Arc::new(Finds("a", 1)))
            .with(Arc::new(Finds("b", 1)));
        let scanner = scanner(set);
        assert_eq!(scanner.probes(), ["a", "b"]);
        let only_b = ScanRequest {
            probes: vec!["b".into()],
            budget_ms: Some(5_000),
            ..ScanRequest::default()
        };
        let inventory = scanner.scan(&only_b).await;
        assert_eq!(inventory.probes.len(), 1);
        assert!(inventory.item("unit:b-0").is_some());
        assert!(inventory.item("unit:a-0").is_none());
    }

    #[test]
    fn the_host_comes_from_the_agents_environment() {
        let host = host_from_env(&BTreeMap::new());
        assert_eq!(host.root, std::path::PathBuf::from("/"));
        assert_eq!(host.engine_socket, Some("/var/run/docker.sock".into()));
        let env: BTreeMap<String, String> = [
            ("ONE_AGENT_HOST_ROOT".to_owned(), "/host".to_owned()),
            (
                "ONE_AGENT_ENGINE_SOCKET".to_owned(),
                "/run/podman/podman.sock".to_owned(),
            ),
        ]
        .into();
        let host = host_from_env(&env);
        assert_eq!(host.root, std::path::PathBuf::from("/host"));
        assert_eq!(host.engine_socket, Some("/run/podman/podman.sock".into()));
    }

    /// Spec 080: a host with an engine socket is watched, whether the socket is there yet or not
    /// (each attempt to open the stream looks for it: an engine that comes up after the agent is
    /// watched); a host with no engine is not.
    #[test]
    fn a_host_with_an_engine_socket_is_watched_before_the_socket_is_there() {
        let scratch = std::env::temp_dir().join(format!("ever-one-watch-{}", std::process::id()));
        let socket = scratch.join("engine.sock");
        assert!(!socket.exists());
        let host = Host::at(&scratch).with_engine(&socket);
        assert_eq!(
            super::watch(&host).is_some(),
            cfg!(feature = "engine"),
            "a build with the engine family watches its socket, there or not"
        );
        assert!(super::watch(&Host::at(&scratch)).is_none(), "no engine");
    }
}
