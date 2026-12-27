//! What the SSH bootstrap's `validate` step runs on a host and how it reads the answer (spec 025
//! decision 4, plan §3): one frozen, read-only script; its output is sections marked `### <name>`.
//! The script changes nothing on the host and reads no value from One: no input reaches it.

use ever_one_node_proto::doctor::Probes;
use ever_one_node_proto::facts::{Distribution, Engine, Facts};

/// The script `validate` runs (`sh -s`, the script on stdin).
pub(crate) const VALIDATE: &str = r#"LC_ALL=C; export LC_ALL
echo '### uname'; uname -srm
echo '### os-release'; cat /etc/os-release 2>/dev/null || cat /usr/lib/os-release 2>/dev/null
echo '### cgroup'; stat -fc %T /sys/fs/cgroup 2>/dev/null
echo '### systemd'; if [ -d /run/systemd/system ]; then echo yes; else echo no; fi
echo '### nproc'; nproc 2>/dev/null || getconf _NPROCESSORS_ONLN 2>/dev/null
echo '### meminfo'; grep MemTotal /proc/meminfo 2>/dev/null
echo '### df'; d=/var/lib/docker; [ -d "$d" ] || d=/var/lib; [ -d "$d" ] || d=/; df -Pk "$d" 2>/dev/null | tail -n 1
echo '### ports'; (ss -ltnH 2>/dev/null || netstat -ltn 2>/dev/null) | awk '{print $4}'
echo '### clock'; date +%s 2>/dev/null; timedatectl show -p NTPSynchronized --value 2>/dev/null
echo '### docker'; docker version --format '{{.Server.Version}}' 2>/dev/null
echo '### podman'; podman version --format '{{.Version}}' 2>/dev/null
echo '### sudo'; if [ "$(id -u)" = 0 ]; then echo root; elif sudo -n true 2>/dev/null; then echo nopasswd; else echo password; fi
echo '### end'
"#;

fn sections(output: &str) -> std::collections::BTreeMap<String, Vec<String>> {
    let mut out = std::collections::BTreeMap::new();
    let mut current: Option<String> = None;
    for line in output.lines() {
        if let Some(name) = line.strip_prefix("### ") {
            current = Some(name.trim().to_owned());
            out.entry(name.trim().to_owned()).or_insert_with(Vec::new);
        } else if let Some(name) = &current
            && let Some(lines) = out.get_mut(name)
            && lines.len() < 512
        {
            lines.push(line.trim_end().to_owned());
        }
    }
    out
}

/// The host's facts and probes from the script's output. `now_unix` is One's clock when the
/// answer arrived (the host's `date +%s` is compared to it).
pub(crate) fn read(output: &str, now_unix: i64) -> (Facts, Probes) {
    let s = sections(output);
    let first = |name: &str| {
        s.get(name)
            .and_then(|l| l.iter().find(|l| !l.trim().is_empty()))
            .map(|l| l.trim().to_owned())
    };
    let mut facts = Facts::default();
    let mut probes = Probes::default();
    if let Some(uname) = first("uname") {
        let mut parts = uname.split_whitespace();
        facts.os = parts.next().map(str::to_ascii_lowercase);
        facts.kernel = parts.next().map(str::to_owned);
        facts.arch = parts.next().map(str::to_owned);
    }
    if let Some(lines) = s.get("os-release") {
        let mut d = Distribution::default();
        for line in lines {
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            let value = value.trim().trim_matches(['"', '\'']).to_owned();
            match key.trim() {
                "ID" => d.id = value,
                "VERSION_ID" => d.version = value,
                "PRETTY_NAME" => d.name = value,
                "ID_LIKE" => d.like = value.split_whitespace().map(str::to_owned).collect(),
                _ => {}
            }
        }
        if !d.id.is_empty() {
            facts.distribution = Some(d);
        }
    }
    facts.cgroup = first("cgroup").map(|t| match t.as_str() {
        "cgroup2fs" => "v2".to_owned(),
        "tmpfs" => "v1".to_owned(),
        other => other.to_owned(),
    });
    facts.systemd = first("systemd").map(|t| t == "yes");
    facts.cpus = first("nproc").and_then(|n| n.parse().ok());
    facts.memory_mib = first("meminfo").and_then(|l| {
        l.strip_prefix("MemTotal:")
            .and_then(|v| v.trim().trim_end_matches("kB").trim().parse::<u64>().ok())
            .map(|kb| kb / 1024)
    });
    probes.data_free_mib = first("df").and_then(|l| {
        // Filesystem 1024-blocks Used Available Capacity Mounted-on
        l.split_whitespace()
            .nth(3)
            .and_then(|v| v.parse::<u64>().ok())
            .map(|kb| kb / 1024)
    });
    if let Some(lines) = s.get("ports") {
        let mut ports: Vec<u16> = lines
            .iter()
            .filter_map(|addr| addr.rsplit(':').next())
            .filter_map(|p| p.parse().ok())
            .collect();
        ports.sort_unstable();
        ports.dedup();
        probes.listening = ports;
    }
    if let Some(lines) = s.get("clock") {
        let mut lines = lines.iter().map(|l| l.trim()).filter(|l| !l.is_empty());
        probes.clock_offset_ms = lines
            .next()
            .and_then(|t| t.parse::<i64>().ok())
            .map(|host| (host - now_unix).saturating_mul(1000));
        probes.time_synced = lines.next().map(|v| v == "yes");
    }
    facts.engine = first("docker")
        .map(|version| Engine {
            name: "docker".into(),
            version,
            ..Engine::default()
        })
        .or_else(|| {
            first("podman").map(|version| Engine {
                name: "podman".into(),
                version,
                ..Engine::default()
            })
        });
    probes.sudo_needs_password = first("sudo").map(|v| v == "password");
    (facts, probes)
}
