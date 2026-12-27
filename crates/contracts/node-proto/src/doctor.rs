//! Server validation (spec 025 / H04 decision 3, scenario 4): what a host must have to be a node,
//! judged from its facts and a few probes. One function, [`check`], used twice: by the agent's
//! `doctor` command (the agent probes its own host) and by the SSH bootstrap's `validate` step
//! (One reads the host's answers to read-only commands). Each finding names a fix.

use serde::{Deserialize, Serialize};

use crate::facts::Facts;

/// How a check came out.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    /// The host meets it.
    Pass,
    /// The host works but a person should look (bootstrap waits for a confirmation).
    Warn,
    /// The host cannot be a node until it is fixed (bootstrap stops before changing anything).
    Fail,
    /// A status a newer agent reports.
    #[serde(other)]
    Unknown,
}

/// One check's result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Finding {
    /// The check (`kernel`, `cgroup`, `disk`, …).
    pub check: String,
    /// How it came out.
    pub status: Status,
    /// What was found.
    pub detail: String,
    /// What to do about it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fix: Option<String>,
}

/// The validation report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct Report {
    /// Every check, in a fixed order.
    pub findings: Vec<Finding>,
}

impl Report {
    /// Whether no check failed.
    #[must_use]
    pub fn passed(&self) -> bool {
        !self.findings.iter().any(|f| f.status == Status::Fail)
    }

    /// Whether some check warns (bootstrap asks a person before going on).
    #[must_use]
    pub fn has_warnings(&self) -> bool {
        self.findings.iter().any(|f| f.status == Status::Warn)
    }

    /// The finding of `check`.
    #[must_use]
    pub fn get(&self, check: &str) -> Option<&Finding> {
        self.findings.iter().find(|f| f.check == check)
    }
}

/// What validation reads beyond the facts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct Probes {
    /// TCP ports something listens on.
    #[serde(default)]
    pub listening: Vec<u16>,
    /// The host's clock minus One's, in milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clock_offset_ms: Option<i64>,
    /// Whether the host keeps its clock in sync (NTP).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub time_synced: Option<bool>,
    /// Free space where the engine keeps its data (or `/` before an engine is installed).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data_free_mib: Option<u64>,
    /// `sudo` needs a password for this user (not supported, Q-H04-3).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sudo_needs_password: Option<bool>,
}

/// The oldest kernel a node runs (decision 3).
pub const MIN_KERNEL: (u32, u32) = (5, 10);
/// Logical CPUs at least.
pub const MIN_CPUS: u32 = 1;
/// Memory at least, as the kernel reports it: a "1 GiB" machine reports a little less.
pub const MIN_MEMORY_MIB: u64 = 900;
/// Free space on the engine's data root at least.
pub const MIN_FREE_MIB: u64 = 10 * 1024;
/// A clock off by more than this fails (tokens and certificates are time-bound).
pub const MAX_OFFSET_FAIL_MS: i64 = 60_000;
/// A clock off by more than this warns.
pub const MAX_OFFSET_WARN_MS: i64 = 2_000;
/// The oldest Docker Engine major a node runs.
pub const MIN_DOCKER_MAJOR: u32 = 24;
/// The oldest Podman major a node runs.
pub const MIN_PODMAN_MAJOR: u32 = 4;
/// The ports the edge needs (spec H06).
pub const EDGE_PORTS: [u16; 2] = [80, 443];

/// Supported distributions: `ID` (or an `ID_LIKE` entry) and the oldest `VERSION_ID`.
/// Fedora's floor is the older of its two current releases and moves with them.
pub const DISTRIBUTIONS: &[(&str, &str, &str)] = &[
    ("debian", "12", "Debian 12 or later"),
    (
        "raspbian",
        "12",
        "Raspberry Pi OS 64-bit (Debian 12) or later",
    ),
    ("ubuntu", "22.04", "Ubuntu 22.04 or later"),
    ("rhel", "9", "RHEL 9 or later"),
    ("almalinux", "9", "AlmaLinux 9 or later"),
    ("rocky", "9", "Rocky Linux 9 or later"),
    ("fedora", "42", "Fedora (the two current releases)"),
    ("amzn", "2023", "Amazon Linux 2023"),
    ("opensuse-leap", "15.6", "openSUSE Leap 15.6 or later"),
];

fn finding(check: &str, status: Status, detail: impl Into<String>, fix: Option<&str>) -> Finding {
    Finding {
        check: check.to_owned(),
        status,
        detail: detail.into(),
        fix: fix.map(str::to_owned),
    }
}

/// The leading numbers of a version (`6.1.0-25-amd64` → `[6, 1, 0]`, `22.04` → `[22, 4]`).
fn numbers(version: &str) -> Vec<u32> {
    version
        .split(|c: char| !c.is_ascii_digit())
        .take_while(|p| !p.is_empty())
        .filter_map(|p| p.parse().ok())
        .collect()
}

fn at_least(version: &str, floor: &str) -> bool {
    let (have, want) = (numbers(version), numbers(floor));
    if have.is_empty() {
        return false;
    }
    for i in 0..want.len().max(have.len()) {
        let (h, w) = (
            have.get(i).copied().unwrap_or(0),
            want.get(i).copied().unwrap_or(0),
        );
        if h != w {
            return h > w;
        }
    }
    true
}

/// Validates a host.
#[must_use]
#[allow(
    clippy::too_many_lines,
    reason = "one check after another, in the report's order"
)]
pub fn check(facts: &Facts, probes: &Probes) -> Report {
    let mut out = Vec::new();
    let unknown = |check: &str, what: &str| {
        finding(
            check,
            Status::Warn,
            format!("{what} could not be read"),
            None,
        )
    };

    // Linux only (Q-H04-4).
    out.push(match facts.os.as_deref() {
        Some("linux") => finding("os", Status::Pass, "Linux", None),
        Some(other) => finding(
            "os",
            Status::Fail,
            format!("{other} is not supported: nodes run Linux"),
            Some("use a Linux server"),
        ),
        None => unknown("os", "the operating system"),
    });

    out.push(
        match facts
            .arch
            .as_deref()
            .map(str::to_ascii_lowercase)
            .as_deref()
        {
            Some("x86_64" | "amd64") => finding("arch", Status::Pass, "x86_64", None),
            Some("aarch64" | "arm64") => finding("arch", Status::Pass, "aarch64", None),
            Some(other) => finding(
                "arch",
                Status::Fail,
                format!("{other} is not supported"),
                Some("use an x86_64 or aarch64 server"),
            ),
            None => unknown("arch", "the architecture"),
        },
    );

    out.push(match facts.kernel.as_deref() {
        Some(k) if at_least(k, &format!("{}.{}", MIN_KERNEL.0, MIN_KERNEL.1)) => {
            finding("kernel", Status::Pass, k, None)
        }
        Some(k) => finding(
            "kernel",
            Status::Fail,
            format!("kernel {k} is older than {}.{}", MIN_KERNEL.0, MIN_KERNEL.1),
            Some("upgrade the distribution or install a newer kernel, then reboot"),
        ),
        None => unknown("kernel", "the kernel version"),
    });

    out.push(match facts.cgroup.as_deref() {
        Some("v2") => finding("cgroup", Status::Pass, "cgroups v2", None),
        Some(other) => finding(
            "cgroup",
            Status::Fail,
            format!("cgroups {other}: nodes need the unified hierarchy (v2)"),
            Some("boot with systemd.unified_cgroup_hierarchy=1 (or a distribution that defaults to cgroups v2)"),
        ),
        None => unknown("cgroup", "the cgroup hierarchy"),
    });

    out.push(match facts.systemd {
        Some(true) => finding("systemd", Status::Pass, "systemd", None),
        Some(false) => finding(
            "systemd",
            Status::Fail,
            "the init system is not systemd",
            Some("use a distribution that runs systemd"),
        ),
        None => unknown("systemd", "the init system"),
    });

    out.push(match &facts.distribution {
        None => unknown("distribution", "/etc/os-release"),
        Some(d) => {
            let ids: Vec<&str> = std::iter::once(d.id.as_str())
                .chain(d.like.iter().map(String::as_str))
                .collect();
            let own = DISTRIBUTIONS.iter().find(|(id, _, _)| *id == d.id);
            let named = if d.name.is_empty() { &d.id } else { &d.name };
            match own {
                Some((_, floor, label)) if at_least(&d.version, floor) => {
                    finding("distribution", Status::Pass, named.clone(), None)
                }
                Some((_, _, label)) => finding(
                    "distribution",
                    Status::Fail,
                    format!("{named} is older than supported ({label})"),
                    Some("upgrade the distribution"),
                ),
                // A derivative of a supported family: it may work; a person decides.
                None if DISTRIBUTIONS.iter().any(|(id, _, _)| ids.contains(id)) => finding(
                    "distribution",
                    Status::Warn,
                    format!("{named} is not on the supported list, but derives from one that is"),
                    Some("prefer a supported distribution; continue only if you accept the risk"),
                ),
                None => finding(
                    "distribution",
                    Status::Fail,
                    format!("{named} is not supported"),
                    Some("use Debian 12+, Ubuntu 22.04+, RHEL, Alma or Rocky 9+, Fedora, Amazon Linux 2023, openSUSE Leap 15.6+ or Raspberry Pi OS 64-bit"),
                ),
            }
        }
    });

    out.push(match facts.cpus {
        Some(n) if n >= MIN_CPUS => finding("cpus", Status::Pass, format!("{n} CPUs"), None),
        Some(n) => finding(
            "cpus",
            Status::Fail,
            format!("{n} CPUs"),
            Some("use a server with at least 1 vCPU"),
        ),
        None => unknown("cpus", "the CPU count"),
    });

    out.push(match facts.memory_mib {
        Some(m) if m >= MIN_MEMORY_MIB => finding("memory", Status::Pass, format!("{m} MiB"), None),
        Some(m) => finding(
            "memory",
            Status::Fail,
            format!("{m} MiB of memory"),
            Some("use a server with at least 1 GiB of memory"),
        ),
        None => unknown("memory", "the memory size"),
    });

    out.push(match probes.data_free_mib {
        Some(f) if f >= MIN_FREE_MIB => {
            finding("disk", Status::Pass, format!("{} GiB free", f / 1024), None)
        }
        Some(f) => finding(
            "disk",
            Status::Fail,
            format!(
                "{}.{} GiB free where the engine keeps its data",
                f / 1024,
                (f % 1024) * 10 / 1024
            ),
            Some("free space or grow the disk: at least 10 GiB free is needed"),
        ),
        None => unknown("disk", "the free space"),
    });

    let taken: Vec<String> = EDGE_PORTS
        .iter()
        .filter(|p| probes.listening.contains(p))
        .map(u16::to_string)
        .collect();
    out.push(if taken.is_empty() {
        finding("ports", Status::Pass, "80 and 443 are free", None)
    } else {
        finding(
            "ports",
            Status::Warn,
            format!(
                "port {} is in use: the edge cannot serve here",
                taken.join(" and ")
            ),
            Some("stop what listens there (`ss -ltnp`), or use this node without public ingress"),
        )
    });

    out.push(match probes.clock_offset_ms {
        Some(o) if o.abs() > MAX_OFFSET_FAIL_MS => finding(
            "clock",
            Status::Fail,
            format!("the clock is {} s off", o / 1000),
            Some("enable time sync (`timedatectl set-ntp true`)"),
        ),
        Some(o) if o.abs() > MAX_OFFSET_WARN_MS || probes.time_synced == Some(false) => finding(
            "clock",
            Status::Warn,
            format!(
                "the clock is {} ms off{}",
                o,
                if probes.time_synced == Some(false) {
                    " and not synchronised"
                } else {
                    ""
                }
            ),
            Some("enable time sync (`timedatectl set-ntp true`)"),
        ),
        Some(o) => finding("clock", Status::Pass, format!("{o} ms off"), None),
        None => unknown("clock", "the clock"),
    });

    out.push(match &facts.engine {
        None => finding("engine", Status::Pass, "no container engine yet: bootstrap installs one", None),
        Some(e) => {
            let major = numbers(&e.version).first().copied().unwrap_or(0);
            let floor = if e.name == "podman" { MIN_PODMAN_MAJOR } else { MIN_DOCKER_MAJOR };
            if major >= floor {
                finding("engine", Status::Pass, format!("{} {}", e.name, e.version), None)
            } else {
                finding(
                    "engine",
                    Status::Fail,
                    format!("{} {} is older than {floor}", e.name, e.version),
                    Some("upgrade the engine; bootstrap never downgrades or replaces an engine you installed"),
                )
            }
        }
    });

    if let Some(true) = probes.sudo_needs_password {
        out.push(finding(
            "sudo",
            Status::Fail,
            "sudo asks this user for a password",
            Some("allow the bootstrap commands without a password (the report prints a sudoers drop-in limited to them), or connect as root"),
        ));
    }

    Report { findings: out }
}
#[cfg(test)]
mod tests {
    use super::{Probes, Status, at_least, check};
    use crate::facts::{Distribution, Engine, Facts};

    /// A host that passes every check (the known-good control of each fixture below).
    fn good() -> (Facts, Probes) {
        let facts = Facts {
            os: Some("linux".into()),
            arch: Some("x86_64".into()),
            kernel: Some("6.1.0-25-amd64".into()),
            distribution: Some(Distribution {
                id: "debian".into(),
                version: "12".into(),
                name: "Debian GNU/Linux 12 (bookworm)".into(),
                like: vec![],
            }),
            cgroup: Some("v2".into()),
            systemd: Some(true),
            cpus: Some(2),
            memory_mib: Some(1_940),
            ..Facts::default()
        };
        let probes = Probes {
            listening: vec![22],
            clock_offset_ms: Some(120),
            time_synced: Some(true),
            data_free_mib: Some(30 * 1024),
            sudo_needs_password: Some(false),
        };
        (facts, probes)
    }

    #[test]
    fn a_good_host_passes_every_check() {
        let (facts, probes) = good();
        let report = check(&facts, &probes);
        assert!(report.passed() && !report.has_warnings(), "{report:#?}");
        for name in [
            "os",
            "arch",
            "kernel",
            "cgroup",
            "systemd",
            "distribution",
            "cpus",
            "memory",
            "disk",
            "ports",
            "clock",
            "engine",
        ] {
            assert_eq!(
                report.get(name).map(|f| f.status),
                Some(Status::Pass),
                "{name}"
            );
        }
    }

    /// Scenario 4: cgroups v1, 2 GB free, port 80 taken, the clock 3 minutes off.
    #[test]
    fn scenario_4_lists_each_finding_with_a_fix() {
        let (mut facts, mut probes) = good();
        facts.cgroup = Some("v1".into());
        probes.data_free_mib = Some(2 * 1024);
        probes.listening = vec![22, 80];
        probes.clock_offset_ms = Some(-180_000);
        let report = check(&facts, &probes);
        assert!(!report.passed());
        for (name, status) in [
            ("cgroup", Status::Fail),
            ("disk", Status::Fail),
            ("ports", Status::Warn),
            ("clock", Status::Fail),
        ] {
            let finding = report.get(name).unwrap();
            assert_eq!(finding.status, status, "{name}: {finding:?}");
            assert!(finding.fix.is_some(), "{name} names a fix");
        }
        assert!(report.get("ports").unwrap().detail.contains("80"));
        assert_eq!(report.get("kernel").unwrap().status, Status::Pass);
    }

    /// Each requirement of decision 3, one fixture at a time, each against the good host.
    #[test]
    #[allow(
        clippy::semicolon_if_nothing_returned,
        reason = "one assignment per fixture closure reads best without braces"
    )]
    fn each_requirement_is_detected() {
        type Break = fn(&mut Facts, &mut Probes);
        let cases: &[(&str, Status, Break)] = &[
            ("os", Status::Fail, |f, _| f.os = Some("windows".into())),
            ("arch", Status::Fail, |f, _| f.arch = Some("riscv64".into())),
            ("kernel", Status::Fail, |f, _| {
                f.kernel = Some("4.19.0-27-amd64".into())
            }),
            ("kernel", Status::Fail, |f, _| {
                f.kernel = Some("5.4.0".into())
            }),
            ("cgroup", Status::Fail, |f, _| {
                f.cgroup = Some("hybrid".into())
            }),
            ("systemd", Status::Fail, |f, _| f.systemd = Some(false)),
            ("distribution", Status::Fail, |f, _| {
                f.distribution.as_mut().unwrap().version = "11".into();
            }),
            ("distribution", Status::Fail, |f, _| {
                *f.distribution.as_mut().unwrap() = Distribution {
                    id: "ubuntu".into(),
                    version: "20.04".into(),
                    ..Distribution::default()
                };
            }),
            ("distribution", Status::Fail, |f, _| {
                *f.distribution.as_mut().unwrap() = Distribution {
                    id: "alpine".into(),
                    version: "3.20".into(),
                    ..Distribution::default()
                };
            }),
            ("distribution", Status::Warn, |f, _| {
                *f.distribution.as_mut().unwrap() = Distribution {
                    id: "linuxmint".into(),
                    version: "22".into(),
                    like: vec!["ubuntu".into(), "debian".into()],
                    ..Distribution::default()
                };
            }),
            ("cpus", Status::Fail, |f, _| f.cpus = Some(0)),
            ("memory", Status::Fail, |f, _| f.memory_mib = Some(480)),
            ("disk", Status::Fail, |_, p| {
                p.data_free_mib = Some(9 * 1024)
            }),
            ("ports", Status::Warn, |_, p| p.listening = vec![443]),
            ("clock", Status::Warn, |_, p| {
                p.clock_offset_ms = Some(5_000)
            }),
            ("clock", Status::Warn, |_, p| p.time_synced = Some(false)),
            ("clock", Status::Fail, |_, p| {
                p.clock_offset_ms = Some(61_000)
            }),
            ("engine", Status::Fail, |f, _| {
                f.engine = Some(Engine {
                    name: "docker".into(),
                    version: "20.10.24".into(),
                    ..Engine::default()
                });
            }),
            ("sudo", Status::Fail, |_, p| {
                p.sudo_needs_password = Some(true)
            }),
        ];
        for (name, status, broken) in cases {
            let (mut facts, mut probes) = good();
            broken(&mut facts, &mut probes);
            let report = check(&facts, &probes);
            let finding = report
                .get(name)
                .unwrap_or_else(|| panic!("{name} is reported"));
            assert_eq!(finding.status, *status, "{name}: {finding:?}");
            // Only that check moved.
            let others = report
                .findings
                .iter()
                .filter(|f| f.check != *name && f.status != Status::Pass)
                .count();
            assert_eq!(others, 0, "{name} broke other checks: {report:#?}");
        }
    }

    #[test]
    fn supported_variants_pass() {
        for (id, version) in [
            ("ubuntu", "24.04"),
            ("ubuntu", "22.04"),
            ("almalinux", "9.4"),
            ("rocky", "10.0"),
            ("rhel", "9.5"),
            ("amzn", "2023"),
            ("opensuse-leap", "15.6"),
            ("debian", "13"),
        ] {
            let (mut facts, probes) = good();
            facts.distribution = Some(Distribution {
                id: id.into(),
                version: version.into(),
                ..Distribution::default()
            });
            let finding = check(&facts, &probes).get("distribution").cloned().unwrap();
            assert_eq!(finding.status, Status::Pass, "{id} {version}: {finding:?}");
        }
        let (mut facts, probes) = good();
        facts.arch = Some("aarch64".into());
        facts.engine = Some(Engine {
            name: "podman".into(),
            version: "5.2.1".into(),
            ..Engine::default()
        });
        assert!(check(&facts, &probes).passed());
    }

    #[test]
    fn what_cannot_be_read_warns_and_never_passes() {
        let report = check(&Facts::default(), &Probes::default());
        assert!(report.has_warnings());
        assert!(
            report
                .findings
                .iter()
                .all(|f| f.check == "ports" || f.check == "engine" || f.status == Status::Warn)
        );
    }

    #[test]
    fn versions_compare_by_their_numbers() {
        assert!(at_least("6.1.0-25-amd64", "5.10"));
        assert!(at_least("5.10.0", "5.10"));
        assert!(!at_least("5.4.0-150-generic", "5.10"));
        assert!(at_least("22.04", "22.04") && at_least("24.04", "22.04"));
        assert!(!at_least("20.04", "22.04"));
        assert!(at_least("15.6", "15.6") && !at_least("15.5", "15.6"));
        assert!(!at_least("", "1") && !at_least("rolling", "1"));
    }
}
