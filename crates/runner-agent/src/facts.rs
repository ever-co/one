//! What this node says about itself (spec 025 / H04 decision 17): kernel, distribution, cgroup
//! version, init system, container engine, CPU, memory, disks, addresses, GPU, virtualization
//! and the cloud provider when the machine names one.
//!
//! Everything is read from the host's own files under [`Probe::root`] (`/` on the host; the
//! container packaging mounts the host's root read-only and points `ONE_AGENT_HOST_ROOT` at it),
//! so the fixtures of the tests are directories. A fact the host does not expose is left out:
//! collecting facts never fails and never changes anything.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use async_trait::async_trait;
use ever_one_node_proto::Facts;
use ever_one_node_proto::facts::{Addresses, Disk, Distribution, Engine};

/// Where the facts come from.
#[async_trait]
pub trait FactsSource: Send + Sync {
    /// The node's facts now.
    async fn facts(&self) -> Facts;
}

/// Reads the host.
#[derive(Debug, Clone)]
pub struct Probe {
    /// The host's root directory.
    pub root: PathBuf,
    /// The engine's API socket, as this process sees it.
    pub engine_socket: PathBuf,
    /// The machine's cloud metadata: asked unless the agent runs in a container.
    pub metadata: crate::metadata::Metadata,
    /// The agent's own image (`ONE_AGENT_IMAGE`), which the container packaging runs the volume
    /// helper from (spec 034 / H13 decision 8).
    pub agent_image: Option<String>,
}

impl Default for Probe {
    fn default() -> Self {
        Self::at("/")
    }
}

/// The engine sockets the agent looks for, in order (spec 026 / H05 decision 1: Docker Engine
/// first, Podman second, rootless Podman for a person's own host).
#[must_use]
pub fn engine_sockets(runtime_dir: Option<&str>) -> Vec<PathBuf> {
    let mut out = vec![
        PathBuf::from("/var/run/docker.sock"),
        PathBuf::from("/run/podman/podman.sock"),
    ];
    if let Some(dir) = runtime_dir {
        out.push(PathBuf::from(dir).join("podman/podman.sock"));
    }
    out
}

impl Probe {
    /// A probe of the host whose root is mounted at `root`.
    #[must_use]
    pub fn at(root: impl Into<PathBuf>) -> Self {
        let root = root.into();
        Self {
            metadata: crate::metadata::Metadata::standard(crate::metadata::Metadata::in_container(
                &root,
            )),
            root,
            engine_socket: PathBuf::from("/var/run/docker.sock"),
            agent_image: None,
        }
    }

    /// From `ONE_AGENT_HOST_ROOT` and `ONE_AGENT_ENGINE_SOCKET` (both optional). Without a
    /// socket named, the first that exists of Docker's, Podman's rootful one and Podman's
    /// rootless one (`$XDG_RUNTIME_DIR/podman/podman.sock`, a BYO host's) (spec 026 / H05
    /// decision 1); Docker's when none does.
    #[must_use]
    pub fn from_env(env: &std::collections::BTreeMap<String, String>) -> Self {
        let get = |k: &str| env.get(k).filter(|v| !v.trim().is_empty());
        let mut probe = get("ONE_AGENT_HOST_ROOT").map_or_else(Self::default, Self::at);
        probe.agent_image = get("ONE_AGENT_IMAGE").cloned();
        if let Some(socket) = get("ONE_AGENT_ENGINE_SOCKET") {
            probe.engine_socket = PathBuf::from(socket);
        } else if let Some(found) = engine_sockets(get("XDG_RUNTIME_DIR").map(String::as_str))
            .into_iter()
            .find(|p| p.exists())
        {
            probe.engine_socket = found;
        }
        probe
    }

    fn path(&self, absolute: &str) -> PathBuf {
        self.root.join(absolute.trim_start_matches('/'))
    }

    fn read(&self, absolute: &str) -> Option<String> {
        // Host files are small; a huge one is not what it claims to be.
        let text = std::fs::read_to_string(self.path(absolute)).ok()?;
        (text.len() <= 4 << 20).then_some(text)
    }

    fn line(&self, absolute: &str) -> Option<String> {
        self.read(absolute)
            .map(|t| t.trim().to_owned())
            .filter(|t| !t.is_empty())
    }

    fn exists(&self, absolute: &str) -> bool {
        self.path(absolute).exists()
    }

    /// Everything that needs no engine.
    #[must_use]
    pub fn host(&self) -> Facts {
        let cpuinfo = self.read("/proc/cpuinfo").unwrap_or_default();
        let dmi = Dmi {
            vendor: self
                .line("/sys/class/dmi/id/sys_vendor")
                .unwrap_or_default(),
            product: self
                .line("/sys/class/dmi/id/product_name")
                .unwrap_or_default(),
            readable: self.exists("/sys/class/dmi/id"),
        };
        let gpus = self.gpus();
        Facts {
            hostname: self
                .line("/proc/sys/kernel/hostname")
                .or_else(|| std::env::var("HOSTNAME").ok())
                .or_else(|| std::env::var("COMPUTERNAME").ok())
                .filter(|h| !h.is_empty()),
            os: Some(std::env::consts::OS.to_owned()),
            arch: Some(std::env::consts::ARCH.to_owned()),
            kernel: self.line("/proc/sys/kernel/osrelease"),
            distribution: self
                .read("/etc/os-release")
                .or_else(|| self.read("/usr/lib/os-release"))
                .and_then(|t| distribution(&t)),
            cgroup: self.cgroup(),
            systemd: self
                .exists("/proc/sys/kernel/osrelease")
                .then(|| self.exists("/run/systemd/system")),
            engine: None,
            cpu_model: cpu_model(&cpuinfo),
            cpus: cpu_count(&cpuinfo).or_else(|| {
                std::thread::available_parallelism()
                    .ok()
                    .and_then(|n| u32::try_from(n.get()).ok())
            }),
            memory_mib: self.read("/proc/meminfo").and_then(|t| memory_mib(&t)),
            disks: self.disks(),
            addresses: addresses(),
            gpu: (!gpus.is_empty() || self.exists("/sys/class/drm"))
                .then(|| gpus.iter().any(|g| g != "intel")),
            gpus,
            virtualization: dmi.virtualization(),
            provider_hint: dmi.provider(),
            region_hint: None,
            cloud: None,
            extra: std::collections::BTreeMap::new(),
        }
    }

    fn cgroup(&self) -> Option<String> {
        if self.exists("/sys/fs/cgroup/cgroup.controllers") {
            Some("v2".into())
        } else if self.exists("/sys/fs/cgroup/unified/cgroup.controllers") {
            Some("hybrid".into())
        } else if self.exists("/sys/fs/cgroup/memory") || self.exists("/sys/fs/cgroup/cpu") {
            Some("v1".into())
        } else {
            None
        }
    }

    fn gpus(&self) -> Vec<String> {
        let mut found = BTreeSet::new();
        if self.exists("/proc/driver/nvidia/version") {
            found.insert("nvidia".to_owned());
        }
        if let Ok(cards) = std::fs::read_dir(self.path("/sys/class/drm")) {
            for card in cards.flatten().take(64) {
                let vendor =
                    std::fs::read_to_string(card.path().join("device/vendor")).unwrap_or_default();
                match vendor.trim() {
                    "0x10de" => found.insert("nvidia".to_owned()),
                    "0x1002" => found.insert("amd".to_owned()),
                    "0x8086" => found.insert("intel".to_owned()),
                    _ => false,
                };
            }
        }
        found.into_iter().collect()
    }

    fn disks(&self) -> Vec<Disk> {
        let mounts = self.read("/proc/mounts").unwrap_or_default();
        let mut seen = BTreeSet::new();
        let mut out = Vec::new();
        for (device, mount, fs) in data_mounts(&mounts) {
            if !seen.insert(device) || out.len() >= 16 {
                continue;
            }
            if let Some((size_mib, free_mib)) = space(&self.path(&mount)) {
                out.push(Disk {
                    mount,
                    fs,
                    size_mib,
                    free_mib,
                });
            }
        }
        out
    }
}

#[async_trait]
impl FactsSource for Probe {
    async fn facts(&self) -> Facts {
        let probe = self.clone();
        // File reads: off the async threads.
        let mut facts = tokio::task::spawn_blocking(move || probe.host())
            .await
            .unwrap_or_default();
        facts.engine = engine(&self.engine_socket).await;
        // The cloud metadata, the DMI's provider asked first; it names the provider and the region
        // when it answers.
        if let Some(cloud) = self.metadata.cloud(facts.provider_hint.as_deref()).await {
            facts.provider_hint = Some(cloud.provider.clone());
            if cloud.region.is_some() {
                facts.region_hint.clone_from(&cloud.region);
            }
            facts.cloud = Some(cloud);
        }
        facts
    }
}

/// `ID`, `VERSION_ID`, `PRETTY_NAME` and `ID_LIKE` of an os-release file.
fn distribution(text: &str) -> Option<Distribution> {
    let mut d = Distribution::default();
    for line in text.lines() {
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
    (!d.id.is_empty()).then_some(d)
}

fn cpu_model(cpuinfo: &str) -> Option<String> {
    cpuinfo
        .lines()
        .filter_map(|l| l.split_once(':'))
        .find(|(k, _)| matches!(k.trim(), "model name" | "Model" | "Hardware" | "cpu model"))
        .map(|(_, v)| v.trim().to_owned())
        .filter(|v| !v.is_empty())
}

fn cpu_count(cpuinfo: &str) -> Option<u32> {
    let n = cpuinfo
        .lines()
        .filter(|l| {
            l.split_once(':')
                .is_some_and(|(k, _)| k.trim() == "processor")
        })
        .count();
    u32::try_from(n).ok().filter(|n| *n > 0)
}

fn memory_mib(meminfo: &str) -> Option<u64> {
    meminfo
        .lines()
        .find_map(|l| l.strip_prefix("MemTotal:"))
        .and_then(|v| v.trim().trim_end_matches("kB").trim().parse::<u64>().ok())
        .map(|kb| kb / 1024)
}

/// The mounts that hold data: `(device, mount point, filesystem)`. Virtual filesystems and the
/// engine's per-container mounts are left out.
fn data_mounts(mounts: &str) -> Vec<(String, String, String)> {
    const REAL: &[&str] = &[
        "ext2", "ext3", "ext4", "xfs", "btrfs", "zfs", "f2fs", "vfat", "exfat", "ntfs", "nfs",
        "nfs4", "cifs", "ceph", "bcachefs",
    ];
    mounts
        .lines()
        .filter_map(|line| {
            let mut parts = line.split_whitespace();
            let (device, mount, fs) = (parts.next()?, parts.next()?, parts.next()?);
            (REAL.contains(&fs)
                && !mount.contains("/docker/")
                && !mount.contains("/containers/")
                && !mount.contains("/kubelet/"))
            // `/proc/mounts` writes a space in a path as `\040`.
            .then(|| {
                (
                    device.to_owned(),
                    mount.replace("\\040", " "),
                    fs.to_owned(),
                )
            })
        })
        .collect()
}

#[cfg(target_os = "linux")]
pub(crate) fn space(path: &Path) -> Option<(u64, u64)> {
    const MIB: u64 = 1024 * 1024;
    let stat = nix::sys::statvfs::statvfs(path).ok()?;
    #[allow(
        clippy::useless_conversion,
        reason = "the field widths differ between Linux targets"
    )]
    let (block, blocks, free) = (
        u64::from(stat.fragment_size()),
        u64::from(stat.blocks()),
        u64::from(stat.blocks_available()),
    );
    Some((
        blocks.saturating_mul(block) / MIB,
        free.saturating_mul(block) / MIB,
    ))
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn space(_path: &Path) -> Option<(u64, u64)> {
    None
}

/// `(total, free)` inodes of the file system holding `path`.
#[cfg(target_os = "linux")]
pub(crate) fn inodes(path: &Path) -> Option<(u64, u64)> {
    let stat = nix::sys::statvfs::statvfs(path).ok()?;
    #[allow(
        clippy::useless_conversion,
        reason = "the field widths differ between Linux targets"
    )]
    let counts = (u64::from(stat.files()), u64::from(stat.files_available()));
    Some(counts)
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn inodes(_path: &Path) -> Option<(u64, u64)> {
    None
}

struct Dmi {
    vendor: String,
    product: String,
    readable: bool,
}

impl Dmi {
    fn text(&self) -> String {
        format!("{} {}", self.vendor, self.product).to_lowercase()
    }

    fn virtualization(&self) -> Option<String> {
        if !self.readable {
            return None;
        }
        let text = self.text();
        let kind = if text.contains("kvm") || text.contains("qemu") || text.contains("openstack") {
            "kvm"
        } else if text.contains("vmware") {
            "vmware"
        } else if text.contains("virtualbox") {
            "virtualbox"
        } else if text.contains("xen") {
            "xen"
        } else if text.contains("microsoft") && text.contains("virtual") {
            "hyperv"
        } else if text.contains("amazon ec2") || text.contains("google") {
            "kvm"
        } else {
            "none"
        };
        Some(kind.to_owned())
    }

    fn provider(&self) -> Option<String> {
        let text = self.text();
        [
            ("digitalocean", "digitalocean"),
            ("hetzner", "hetzner"),
            ("amazon ec2", "aws"),
            ("google", "gcp"),
            ("microsoft corporation virtual machine", "azure"),
            ("vultr", "vultr"),
            ("linode", "linode"),
            ("akamai", "linode"),
            ("scaleway", "scaleway"),
            ("ovh", "ovh"),
            ("upcloud", "upcloud"),
        ]
        .iter()
        .find(|(needle, _)| text.contains(needle))
        .map(|(_, provider)| (*provider).to_owned())
    }
}

#[cfg_attr(
    not(target_os = "linux"),
    allow(dead_code, reason = "read on Linux; the tests run everywhere")
)]
fn classify(addresses: &mut Addresses, ip: std::net::IpAddr) {
    match ip {
        std::net::IpAddr::V4(v4) => {
            let o = v4.octets();
            if v4.is_loopback() || v4.is_link_local() || v4.is_unspecified() || v4.is_broadcast() {
                return;
            }
            // RFC 1918 and the carrier-grade NAT range are private.
            if v4.is_private() || (o[0] == 100 && (64..128).contains(&o[1])) {
                addresses.private_v4.push(v4.to_string());
            } else {
                addresses.public_v4.push(v4.to_string());
            }
        }
        std::net::IpAddr::V6(v6) => {
            let first = v6.segments()[0];
            if v6.is_loopback() || v6.is_unspecified() || (first & 0xffc0) == 0xfe80 {
                return;
            }
            if (first & 0xfe00) == 0xfc00 {
                addresses.private_v6.push(v6.to_string());
            } else if (first & 0xe000) == 0x2000 {
                addresses.public_v6.push(v6.to_string());
            }
        }
    }
}

/// Interfaces that belong to the engine or an overlay, not to the host's own network.
#[cfg_attr(
    not(target_os = "linux"),
    allow(dead_code, reason = "read on Linux; the tests run everywhere")
)]
fn engine_interface(name: &str) -> bool {
    [
        "docker", "br-", "veth", "cni", "flannel", "cali", "virbr", "podman", "lxc",
    ]
    .iter()
    .any(|prefix| name.starts_with(prefix))
}

#[cfg(target_os = "linux")]
fn addresses() -> Addresses {
    let mut out = Addresses::default();
    let Ok(interfaces) = nix::ifaddrs::getifaddrs() else {
        return out;
    };
    for interface in interfaces {
        if engine_interface(&interface.interface_name) {
            continue;
        }
        let Some(address) = interface.address else {
            continue;
        };
        if let Some(v4) = address.as_sockaddr_in() {
            classify(&mut out, std::net::IpAddr::V4(v4.ip()));
        } else if let Some(v6) = address.as_sockaddr_in6() {
            classify(&mut out, std::net::IpAddr::V6(v6.ip()));
        }
    }
    for list in [
        &mut out.public_v4,
        &mut out.public_v6,
        &mut out.private_v4,
        &mut out.private_v6,
    ] {
        list.sort();
        list.dedup();
        list.truncate(16);
    }
    out
}

#[cfg(not(target_os = "linux"))]
fn addresses() -> Addresses {
    Addresses::default()
}

/// The engine behind `socket`, when one answers within two seconds.
#[cfg(target_os = "linux")]
pub async fn engine(socket: &Path) -> Option<Engine> {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    let ask = async {
        let mut stream = tokio::net::UnixStream::connect(socket).await.ok()?;
        // HTTP/1.0: the engine answers with a plain body and closes.
        stream
            .write_all(b"GET /version HTTP/1.0\r\nHost: engine\r\n\r\n")
            .await
            .ok()?;
        let mut answer = Vec::new();
        stream
            .take(256 * 1024)
            .read_to_end(&mut answer)
            .await
            .ok()?;
        Some(answer)
    };
    let answer = tokio::time::timeout(std::time::Duration::from_secs(2), ask)
        .await
        .ok()??;
    parse_engine(&String::from_utf8_lossy(&answer))
}

/// No engine socket on this platform.
#[cfg(not(target_os = "linux"))]
#[allow(
    clippy::unused_async,
    reason = "the same signature as the Linux reader"
)]
pub async fn engine(_socket: &Path) -> Option<Engine> {
    None
}

/// The engine named by the HTTP answer of `GET /version`.
#[cfg_attr(
    not(target_os = "linux"),
    allow(dead_code, reason = "the engine socket is read on Linux")
)]
fn parse_engine(answer: &str) -> Option<Engine> {
    let (head, body) = answer.split_once("\r\n\r\n")?;
    if !head.lines().next()?.contains(" 200") {
        return None;
    }
    let version: serde_json::Value = serde_json::from_str(body.trim()).ok()?;
    let text = |key: &str| {
        version
            .get(key)
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
            .to_owned()
    };
    // Podman's compatibility API names itself in `Components`.
    let podman = version
        .get("Components")
        .and_then(serde_json::Value::as_array)
        .is_some_and(|c| {
            c.iter().any(|c| {
                c.get("Name")
                    .and_then(serde_json::Value::as_str)
                    .is_some_and(|n| n.to_lowercase().contains("podman"))
            })
        });
    let found = Engine {
        name: if podman { "podman" } else { "docker" }.to_owned(),
        version: text("Version"),
        api_version: text("ApiVersion"),
        rootless: false,
    };
    (!found.version.is_empty()).then_some(found)
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use ever_one_node_proto::facts::Addresses;

    use super::{Probe, classify, data_mounts, engine_interface, parse_engine};

    fn write(root: &Path, file: &str, text: &str) {
        let path = root.join(file.trim_start_matches('/'));
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    /// A host as its files describe it: Debian 12 on KVM at a cloud, cgroups v2, systemd.
    fn debian(root: &Path) {
        write(root, "/proc/sys/kernel/hostname", "web-1\n");
        write(root, "/proc/sys/kernel/osrelease", "6.1.0-25-amd64\n");
        write(
            root,
            "/etc/os-release",
            "PRETTY_NAME=\"Debian GNU/Linux 12 (bookworm)\"\nNAME=\"Debian GNU/Linux\"\nVERSION_ID=\"12\"\nID=debian\n",
        );
        write(root, "/sys/fs/cgroup/cgroup.controllers", "cpu memory io\n");
        write(root, "/run/systemd/system/.keep", "");
        write(
            root,
            "/proc/cpuinfo",
            "processor\t: 0\nmodel name\t: Example CPU @ 2.50GHz\n\nprocessor\t: 1\nmodel name\t: Example CPU @ 2.50GHz\n",
        );
        write(
            root,
            "/proc/meminfo",
            "MemTotal:        4028440 kB\nMemFree:  1 kB\n",
        );
        write(root, "/sys/class/dmi/id/sys_vendor", "DigitalOcean\n");
        write(root, "/sys/class/dmi/id/product_name", "Droplet\n");
        write(root, "/sys/class/drm/card0/device/vendor", "0x10de\n");
    }

    #[test]
    fn a_host_is_read_from_its_files() {
        let dir = tempdir("facts-debian");
        debian(&dir);
        let facts = Probe::at(&dir).host();
        assert_eq!(facts.hostname.as_deref(), Some("web-1"));
        assert_eq!(facts.kernel.as_deref(), Some("6.1.0-25-amd64"));
        let distribution = facts.distribution.unwrap();
        assert_eq!(
            (distribution.id.as_str(), distribution.version.as_str()),
            ("debian", "12")
        );
        assert_eq!(distribution.name, "Debian GNU/Linux 12 (bookworm)");
        assert_eq!(facts.cgroup.as_deref(), Some("v2"));
        assert_eq!(facts.systemd, Some(true));
        assert_eq!(facts.cpu_model.as_deref(), Some("Example CPU @ 2.50GHz"));
        assert_eq!(facts.cpus, Some(2));
        assert_eq!(facts.memory_mib, Some(3934));
        assert_eq!(facts.provider_hint.as_deref(), Some("digitalocean"));
        assert_eq!(facts.gpu, Some(true));
        assert_eq!(facts.gpus, vec!["nvidia".to_owned()]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn what_a_host_does_not_expose_is_left_out_and_older_hosts_read_differently() {
        // An empty root: nothing is claimed.
        let dir = tempdir("facts-empty");
        let facts = Probe::at(&dir).host();
        assert!(facts.kernel.is_none() && facts.distribution.is_none());
        assert!(facts.cgroup.is_none() && facts.systemd.is_none());
        assert!(facts.memory_mib.is_none() && facts.gpu.is_none());
        assert!(facts.virtualization.is_none() && facts.provider_hint.is_none());

        // cgroups v1, no systemd, a bare-metal vendor, an integrated graphics chip only.
        write(&dir, "/proc/sys/kernel/osrelease", "4.19.0\n");
        write(&dir, "/sys/fs/cgroup/memory/.keep", "");
        write(
            &dir,
            "/usr/lib/os-release",
            "ID=\"alpine\"\nID_LIKE=\"a b\"\n",
        );
        write(
            &dir,
            "/sys/class/dmi/id/sys_vendor",
            "Example Computers Inc.\n",
        );
        write(&dir, "/sys/class/drm/card0/device/vendor", "0x8086\n");
        let facts = Probe::at(&dir).host();
        assert_eq!(facts.cgroup.as_deref(), Some("v1"));
        assert_eq!(facts.systemd, Some(false));
        assert_eq!(facts.distribution.as_ref().unwrap().id, "alpine");
        assert_eq!(facts.distribution.unwrap().like, vec!["a", "b"]);
        assert_eq!(facts.virtualization.as_deref(), Some("none"));
        assert_eq!(facts.provider_hint, None);
        assert_eq!(
            facts.gpu,
            Some(false),
            "an integrated chip is not a GPU to schedule on"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn only_data_mounts_are_reported() {
        let mounts = "\
/dev/vda1 / ext4 rw,relatime 0 0
proc /proc proc rw 0 0
tmpfs /run tmpfs rw 0 0
overlay /var/lib/docker/overlay2/abc/merged overlay rw 0 0
/dev/vdb /mnt/my\\040data xfs rw 0 0
/dev/vda1 /var/lib/docker/volumes/x ext4 rw 0 0
";
        assert_eq!(
            data_mounts(mounts),
            vec![
                ("/dev/vda1".to_owned(), "/".to_owned(), "ext4".to_owned()),
                (
                    "/dev/vdb".to_owned(),
                    "/mnt/my data".to_owned(),
                    "xfs".to_owned()
                ),
            ]
        );
    }

    #[test]
    fn addresses_are_sorted_into_public_and_private() {
        let mut a = Addresses::default();
        for ip in [
            "127.0.0.1",
            "169.254.1.1",
            "10.0.0.5",
            "192.168.1.9",
            "100.64.3.2",
            "203.0.113.10",
            "::1",
            "fe80::1",
            "fd00::5",
            "2001:db8::10",
        ] {
            classify(&mut a, ip.parse().unwrap());
        }
        assert_eq!(a.private_v4, vec!["10.0.0.5", "192.168.1.9", "100.64.3.2"]);
        assert_eq!(a.public_v4, vec!["203.0.113.10"]);
        assert_eq!(a.private_v6, vec!["fd00::5"]);
        assert_eq!(a.public_v6, vec!["2001:db8::10"]);
        assert!(engine_interface("docker0") && engine_interface("veth12ab"));
        assert!(!engine_interface("eth0") && !engine_interface("enp1s0"));
    }

    #[test]
    fn the_engine_is_read_from_its_version_answer() {
        let ok = "HTTP/1.0 200 OK\r\nContent-Type: application/json\r\n\r\n{\"Version\":\"27.3.1\",\"ApiVersion\":\"1.47\",\"Components\":[{\"Name\":\"Engine\"}]}\n";
        let engine = parse_engine(ok).unwrap();
        assert_eq!(
            (
                engine.name.as_str(),
                engine.version.as_str(),
                engine.api_version.as_str()
            ),
            ("docker", "27.3.1", "1.47")
        );
        let podman = "HTTP/1.0 200 OK\r\n\r\n{\"Version\":\"5.2.0\",\"ApiVersion\":\"1.41\",\"Components\":[{\"Name\":\"Podman Engine\"}]}";
        assert_eq!(parse_engine(podman).unwrap().name, "podman");
        // Not an engine: an error status, no body, not JSON.
        assert!(parse_engine("HTTP/1.0 500 Internal Server Error\r\n\r\n{}").is_none());
        assert!(parse_engine("HTTP/1.0 200 OK\r\n\r\nnot json").is_none());
        assert!(parse_engine("garbage").is_none());
    }

    /// Spec 026 / H05 decision 1: Docker's socket first, then Podman's rootful one, then the
    /// rootless one of the user the agent runs as.
    #[test]
    fn the_engine_sockets_are_looked_for_in_order() {
        let sockets = super::engine_sockets(Some("/run/user/1000"));
        assert_eq!(
            sockets,
            [
                std::path::PathBuf::from("/var/run/docker.sock"),
                std::path::PathBuf::from("/run/podman/podman.sock"),
                std::path::PathBuf::from("/run/user/1000/podman/podman.sock"),
            ]
        );
        assert_eq!(super::engine_sockets(None).len(), 2);
    }

    fn tempdir(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("ever-one-{name}-{}", ulid::Ulid::new()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }
}
