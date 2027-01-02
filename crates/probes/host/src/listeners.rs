//! The [`Listeners`] probe: sockets something on the host listens on, and who holds them.

use std::collections::{BTreeMap, BTreeSet};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use async_trait::async_trait;
use ever_one_discovery_api::inventory::{key_of, rel};
use ever_one_discovery_api::{Host, Item, Probe, Skip, State, kinds, redact};
use serde_json::{Map, Value};

use crate::text::{MAX_TEXT, clip, found_by, numeric_entries, some_text, stem};

/// The most listeners one scan reports.
pub const MAX_LISTENERS: usize = 1_000;

/// The most socket rows read from the four `/proc/net` files together.
const MAX_ROWS: usize = 4 * MAX_LISTENERS;

/// The most processes walked to find who holds a socket.
pub const MAX_PIDS: usize = 20_000;

/// The most `/proc/<pid>/fd/*` links read in one scan.
pub const MAX_FD_LINKS: usize = 200_000;

/// The longest command line of an owner, in characters.
const MAX_COMMAND: usize = 300;

/// The four socket tables and the protocol of each.
const TABLES: &[(&str, Proto)] = &[
    ("/proc/net/tcp", Proto::Tcp),
    ("/proc/net/tcp6", Proto::Tcp),
    ("/proc/net/udp", Proto::Udp),
    ("/proc/net/udp6", Proto::Udp),
];

/// Listening sockets (probe id `listeners`), as items of kind [`kinds::LISTENER`].
///
/// - **Where:** `/proc/net/tcp` and `/proc/net/tcp6` (rows in state `0A`, LISTEN) and
///   `/proc/net/udp` and `/proc/net/udp6` (bound sockets that are not connected: the remote
///   address is all zeros and the remote port 0; a local port 0 is skipped). These are the
///   sockets of the network namespace `/proc/net` belongs to. The kernel writes listening
///   sockets first, so the 1 MiB a probe reads of a file holds them even on a busy host.
/// - **Who:** the socket's inode is matched to the `socket:[<inode>]` targets of the links in
///   `/proc/<pid>/fd/`, walking pids in ascending order (the lowest pid holding a socket, usually
///   the parent of a pre-forked server, is its owner). The owner's `comm`, `cmdline` (redacted),
///   `exe` link, user (`Uid:` of `status`, named through `/etc/passwd`) and cgroup (`cgroup`:
///   the `system.slice` unit, or the id of a container) describe it. No pid is reported.
/// - **Merge:** the `0.0.0.0` and `::` listeners of one protocol and port with the same owner are
///   one item with the address `*`; a lone wildcard keeps its address.
/// - **Item:** native name `<proto>/<address>:<port>` (IPv6 in brackets), name `:<port>/<proto>`,
///   [`State::Running`]; attrs `proto`, `address`, `port`, `scope`, `process`, `cgroup_unit`,
///   `cgroup_container`; a [`rel::OWNED_BY`] link to the unit in `cgroup_unit`.
/// - **Bounds:** at most [`MAX_LISTENERS`] items, 4,000 socket rows, [`MAX_PIDS`] processes,
///   [`MAX_FD_LINKS`] descriptor links, 2,000 descriptors per process, owner commands of at most
///   300 characters.
#[derive(Debug, Clone, Copy, Default)]
pub struct Listeners;

/// A transport protocol.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum Proto {
    Tcp,
    Udp,
}

impl Proto {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Tcp => "tcp",
            Self::Udp => "udp",
        }
    }
}

/// One listening socket of a `/proc/net` table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Socket {
    pub(crate) proto: Proto,
    pub(crate) address: IpAddr,
    pub(crate) port: u16,
    pub(crate) inode: u64,
}

/// The listening sockets of the `/proc/net/{tcp,tcp6,udp,udp6}` table `text`. An IPv4-mapped
/// IPv6 address is returned as IPv4.
pub(crate) fn parse_net(text: &str, proto: Proto) -> Vec<Socket> {
    text.lines()
        .filter_map(|line| {
            let fields: Vec<&str> = line.split_whitespace().take(10).collect();
            let [_, local, remote, state, _, _, _, _, _, inode] = fields.as_slice() else {
                return None;
            };
            let (address, port) = endpoint(local)?;
            let (remote_address, remote_port) = endpoint(remote)?;
            let listening = match proto {
                Proto::Tcp => state.eq_ignore_ascii_case("0A"),
                Proto::Udp => remote_address.is_unspecified() && remote_port == 0,
            };
            (listening && port != 0).then_some(Socket {
                proto,
                address,
                port,
                inode: inode.parse().ok()?,
            })
        })
        .collect()
}

/// An address and port as `/proc/net` writes them (`0100007F:1F90` is `127.0.0.1:8080`): the
/// address in 32-bit words of the host's byte order (little-endian on every host Ever One runs
/// on), the port in hex.
pub(crate) fn endpoint(text: &str) -> Option<(IpAddr, u16)> {
    let (address, port) = text.split_once(':')?;
    let port = u16::from_str_radix(port, 16).ok()?;
    let address = match address.len() {
        8 => IpAddr::V4(Ipv4Addr::from(word(address)?.to_le_bytes())),
        32 => {
            let mut bytes = [0_u8; 16];
            for (at, chunk) in bytes.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                let hex = address.get(at * 8..at * 8 + 8)?;
                *chunk = word(hex)?.to_le_bytes();
            }
            let v6 = Ipv6Addr::from(bytes);
            v6.to_ipv4_mapped().map_or(IpAddr::V6(v6), IpAddr::V4)
        }
        _ => return None,
    };
    Some((address, port))
}

fn word(hex: &str) -> Option<u32> {
    hex.bytes()
        .all(|b| b.is_ascii_hexdigit())
        .then(|| u32::from_str_radix(hex, 16).ok())
        .flatten()
}

/// Who an address is reachable by (`loopback`, `any`, `private`, `public`): the contract's, which
/// the exposure verdict reads (spec 080).
pub(crate) use ever_one_discovery_api::exposure::scope;

/// The inode of a descriptor link's target `socket:[<inode>]`.
pub(crate) fn socket_inode(target: &str) -> Option<u64> {
    target
        .strip_prefix("socket:[")?
        .strip_suffix(']')?
        .parse()
        .ok()
}

/// What a process's `cgroup` file says about who runs it.
#[derive(Debug, Clone, Default, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Cgroup {
    /// The service unit under `system.slice` (`nginx.service`).
    pub(crate) unit: Option<String>,
    /// The 64-hex id of the container.
    pub(crate) container: Option<String>,
}

/// The unit or container of a `/proc/<pid>/cgroup` file `text` (`hierarchy:controllers:path`
/// lines, cgroup v1 or v2). A container id is a 64-hex segment, bare (`/docker/<id>`) or after a
/// runtime's prefix (`docker-<id>.scope`, `libpod-<id>.scope`, `cri-containerd-<id>.scope`,
/// `crio-<id>.scope`, `…slice:cri-containerd:<id>`). A process in a container has no unit.
pub(crate) fn parse_cgroup(text: &str) -> Cgroup {
    let mut out = Cgroup::default();
    for line in text.lines() {
        let mut parts = line.splitn(3, ':');
        let (Some(_), Some(_), Some(path)) = (parts.next(), parts.next(), parts.next()) else {
            continue;
        };
        if out.container.is_none() {
            out.container = container_id(path);
        }
        if out.unit.is_none() {
            out.unit = system_unit(path);
        }
    }
    if out.container.is_some() {
        out.unit = None;
    }
    out
}

fn container_id(path: &str) -> Option<String> {
    path.split('/')
        .rev()
        .flat_map(|segment| segment.rsplit(':'))
        .find_map(|part| {
            let part = stem(part, ".scope").unwrap_or(part);
            let id = part.rsplit('-').next().unwrap_or(part);
            (id.len() == 64 && id.bytes().all(|b| b.is_ascii_hexdigit()))
                .then(|| id.to_ascii_lowercase())
        })
}

fn system_unit(path: &str) -> Option<String> {
    let segments: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    let at = segments.iter().position(|s| *s == "system.slice")?;
    segments
        .get(at + 1..)?
        .iter()
        .rev()
        .find(|segment| stem(segment, ".service").is_some())
        .map(|segment| clip(segment, MAX_TEXT))
}

/// A command line from `/proc/<pid>/cmdline` (NUL-separated), redacted. Every argument goes to
/// [`redact::arguments`] whole: it reads an argument of several words as a line of its own, so a
/// secret inside a `sh -c` script or a rewritten process title loses its value too, and a value
/// of several words (a header, a quoted password) goes to its end.
pub(crate) fn parse_cmdline(raw: &str) -> Option<String> {
    let arguments: Vec<String> = raw
        .split('\0')
        .filter(|argument| !argument.trim().is_empty())
        .map(str::to_owned)
        .collect();
    some_text(&redact::arguments(&arguments).join(" "), MAX_COMMAND)
}

/// The real uid on the `Uid:` line of a `/proc/<pid>/status` file.
pub(crate) fn parse_uid(status: &str) -> Option<u32> {
    status
        .lines()
        .find_map(|line| line.strip_prefix("Uid:"))?
        .split_whitespace()
        .next()?
        .parse()
        .ok()
}

/// The user names of a `/etc/passwd` file, by uid.
pub(crate) fn parse_passwd(text: &str) -> BTreeMap<u32, String> {
    text.lines()
        .filter(|line| !line.trim_start().starts_with('#'))
        .filter_map(|line| {
            let mut fields = line.split(':');
            let name = fields.next()?.trim();
            let uid = fields.nth(1)?.trim().parse().ok()?;
            (!name.is_empty()).then(|| (uid, clip(name, 64)))
        })
        .collect()
}

/// Who holds a socket, as far as its files tell.
#[derive(Debug, Clone, Default, PartialEq, Eq, PartialOrd, Ord)]
struct Owner {
    comm: Option<String>,
    exe: Option<String>,
    exe_deleted: bool,
    command: Option<String>,
    user: Option<String>,
    cgroup: Cgroup,
}

impl Owner {
    fn of(host: &Host, pid: u32, users: &BTreeMap<u32, String>) -> Self {
        let base = format!("/proc/{pid}");
        let (exe, exe_deleted) =
            host.link_target(&format!("{base}/exe"))
                .map_or((None, false), |target| {
                    let (path, deleted) = target
                        .strip_suffix(" (deleted)")
                        .map_or((target.as_str(), false), |path| (path, true));
                    (some_text(path, MAX_TEXT), deleted)
                });
        let user = host
            .read(&format!("{base}/status"))
            .and_then(|status| parse_uid(&status))
            .map(|uid| users.get(&uid).cloned().unwrap_or_else(|| uid.to_string()));
        Self {
            comm: host
                .read(&format!("{base}/comm"))
                .and_then(|comm| some_text(&comm, 64)),
            exe,
            exe_deleted,
            command: host
                .read(&format!("{base}/cmdline"))
                .and_then(|raw| parse_cmdline(&raw)),
            user,
            cgroup: host
                .read(&format!("{base}/cgroup"))
                .map_or_default(|text| parse_cgroup(&text)),
        }
    }

    /// The `process` attribute, when anything is known about the process.
    fn process(&self) -> Option<Value> {
        let mut map = Map::new();
        let mut put = |name: &str, value: Option<&String>| {
            if let Some(value) = value {
                map.insert(name.to_owned(), Value::from(value.as_str()));
            }
        };
        put("comm", self.comm.as_ref());
        put("exe", self.exe.as_ref());
        put("command", self.command.as_ref());
        put("user", self.user.as_ref());
        if self.exe_deleted {
            map.insert("exe_deleted".to_owned(), Value::Bool(true));
        }
        (!map.is_empty()).then_some(Value::Object(map))
    }
}

/// A listener before it becomes an item. `address` is `None` for the merged wildcard (`*`).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Listen {
    proto: Proto,
    address: Option<IpAddr>,
    port: u16,
    owner: Option<Owner>,
}

impl Listen {
    fn native(&self) -> String {
        let host = match self.address {
            None => "*".to_owned(),
            Some(IpAddr::V4(v4)) => v4.to_string(),
            Some(IpAddr::V6(v6)) => format!("[{v6}]"),
        };
        format!("{}/{host}:{}", self.proto.as_str(), self.port)
    }

    fn item(&self) -> Item {
        let address = self
            .address
            .map_or_else(|| "*".to_owned(), |a| a.to_string());
        let scope = self.address.map_or("any", scope);
        let owner = self.owner.as_ref();
        let unit = owner.and_then(|o| o.cgroup.unit.clone());
        let mut item = Item::new(
            kinds::LISTENER,
            &self.native(),
            format!(":{}/{}", self.port, self.proto.as_str()),
        )
        .in_state(State::Running)
        .attr("proto", self.proto.as_str())
        .attr("address", address)
        .attr("port", self.port)
        .attr("scope", scope)
        .attr("process", owner.and_then(Owner::process))
        .attr("cgroup_unit", unit.clone())
        .attr(
            "cgroup_container",
            owner.and_then(|o| o.cgroup.container.clone()),
        );
        if let Some(unit) = unit {
            item.add_link(rel::OWNED_BY, key_of(kinds::UNIT, &unit));
        }
        item
    }
}

/// `listens` with the `0.0.0.0` and `::` entries of one protocol, port and owner merged into one
/// `*` entry, one entry per native name (the first in order wins), sorted.
fn merge(mut listens: Vec<Listen>) -> Vec<Listen> {
    let wildcard = |listen: &Listen, v6: bool| {
        listen
            .address
            .is_some_and(|a| a.is_unspecified() && a.is_ipv6() == v6)
    };
    let group = |listen: &Listen| (listen.proto, listen.port, listen.owner.clone());
    let v4: BTreeSet<_> = listens
        .iter()
        .filter(|l| wildcard(l, false))
        .map(group)
        .collect();
    let v6: BTreeSet<_> = listens
        .iter()
        .filter(|l| wildcard(l, true))
        .map(group)
        .collect();
    listens.sort();
    let mut out: BTreeMap<String, Listen> = BTreeMap::new();
    for mut listen in listens {
        let key = group(&listen);
        if listen.address.is_some_and(|a| a.is_unspecified())
            && v4.contains(&key)
            && v6.contains(&key)
        {
            listen.address = None;
        }
        out.entry(listen.native()).or_insert(listen);
    }
    out.into_values().collect()
}

/// The lowest pid holding each of `inodes`.
fn holders(host: &Host, inodes: &BTreeSet<u64>) -> BTreeMap<u64, u32> {
    let mut found = BTreeMap::new();
    let mut budget = MAX_FD_LINKS;
    for pid in numeric_entries(host, "/proc", MAX_PIDS) {
        if found.len() == inodes.len() || budget == 0 {
            break;
        }
        let dir = format!("/proc/{pid}/fd");
        for fd in host.list(&dir) {
            if budget == 0 {
                break;
            }
            budget -= 1;
            if let Some(inode) = host
                .link_target(&format!("{dir}/{fd}"))
                .and_then(|target| socket_inode(&target))
                && inodes.contains(&inode)
            {
                found.entry(inode).or_insert(pid);
            }
        }
    }
    found
}

#[async_trait]
impl Probe for Listeners {
    fn id(&self) -> &'static str {
        "listeners"
    }

    async fn scan(&self, host: &Host) -> Result<Vec<Item>, Skip> {
        let tables: Vec<(String, Proto)> = TABLES
            .iter()
            .filter_map(|(path, proto)| host.read(path).map(|text| (text, *proto)))
            .collect();
        if tables.is_empty() {
            return Err(Skip::because("no /proc/net socket table"));
        }
        let sockets: Vec<Socket> = tables
            .iter()
            .flat_map(|(text, proto)| parse_net(text, *proto))
            .take(MAX_ROWS)
            .collect();
        let inodes: BTreeSet<u64> = sockets
            .iter()
            .map(|s| s.inode)
            .filter(|inode| *inode != 0)
            .collect();
        let held = holders(host, &inodes);
        let users = host
            .read("/etc/passwd")
            .map_or_default(|text| parse_passwd(&text));
        let mut owners: BTreeMap<u32, Owner> = BTreeMap::new();
        let listens: Vec<Listen> = sockets
            .iter()
            .map(|socket| Listen {
                proto: socket.proto,
                address: Some(socket.address),
                port: socket.port,
                owner: held.get(&socket.inode).map(|pid| {
                    owners
                        .entry(*pid)
                        .or_insert_with(|| Owner::of(host, *pid, &users))
                        .clone()
                }),
            })
            .collect();
        let items = merge(listens)
            .iter()
            .take(MAX_LISTENERS)
            .map(Listen::item)
            .collect();
        Ok(found_by(items, self.id()))
    }
}

#[cfg(test)]
mod tests {
    use std::net::IpAddr;

    use ever_one_discovery_api::{Host, Item, Probe, State};
    use serde_json::json;

    use super::{
        Cgroup, Listeners, Proto, Socket, endpoint, parse_cgroup, parse_cmdline, parse_net,
        parse_passwd, parse_uid, scope, socket_inode,
    };
    use crate::testing::{fixture, put};

    const HEADER: &str = "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode\n";

    const TCP: &str = "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode\n\
   0: 00000000:0016 00000000:0000 0A 00000000:00000000 00:00000000 00000000     0        0 1001 1 0000000000000000 100 0 0 10 0\n\
   1: 0100007F:1538 00000000:0000 0A 00000000:00000000 00:00000000 00000000   112        0 1002 1 0000000000000000 100 0 0 10 0\n\
   2: 0100007F:1538 0200007F:D431 01 00000000:00000000 00:00000000 00000000   112        0 1003 1 0000000000000000 20 4 30 10 -1\n\
   3: 0F02000A:1F90 00000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 1004 1 0000000000000000 100 0 0 10 0\n";

    const TCP6: &str = "  sl  local_address                         remote_address                        st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode\n\
   0: 00000000000000000000000000000000:0016 00000000000000000000000000000000:0000 0A 00000000:00000000 00:00000000 00000000     0        0 2001 1 0000000000000000 100 0 0 10 0\n\
   1: 00000000000000000000000001000000:1F91 00000000000000000000000000000000:0000 0A 00000000:00000000 00:00000000 00000000     0        0 2002 1 0000000000000000 100 0 0 10 0\n\
   2: 0000000000000000FFFF00000100007F:18EB 00000000000000000000000000000000:0000 0A 00000000:00000000 00:00000000 00000000     0        0 2003 1 0000000000000000 100 0 0 10 0\n\
   3: 00000000000000000000000001000000:1F91 00000000000000000000000001000000:E2A4 01 00000000:00000000 00:00000000 00000000     0        0 2004 1 0000000000000000 20 4 30 10 -1\n";

    const UDP: &str = "   sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode ref pointer drops\n\
  100: 3500007F:0035 00000000:0000 07 00000000:00000000 00:00000000 00000000   101        0 3001 2 0000000000000000 0\n\
  101: 00000000:0044 00000000:0000 07 00000000:00000000 00:00000000 00000000     0        0 3002 2 0000000000000000 0\n\
  102: 0F02000A:9C40 08080808:0035 01 00000000:00000000 00:00000000 00000000  1000        0 3003 2 0000000000000000 0\n\
  103: 00000000:0000 00000000:0000 07 00000000:00000000 00:00000000 00000000     0        0 3004 2 0000000000000000 0\n";

    const UDP6: &str = "  sl  local_address                         remote_address                        st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode ref pointer drops\n\
   0: 00000000000000000000000000000000:14E9 00000000000000000000000000000000:0000 07 00000000:00000000 00:00000000 00000000   107        0 4001 2 0000000000000000 0\n";

    fn ip(text: &str) -> IpAddr {
        text.parse().unwrap()
    }

    fn socket(proto: Proto, address: &str, port: u16, inode: u64) -> Socket {
        Socket {
            proto,
            address: ip(address),
            port,
            inode,
        }
    }

    #[test]
    fn endpoints_decode_from_host_order_hex() {
        assert_eq!(endpoint("0100007F:1F90"), Some((ip("127.0.0.1"), 8080)));
        assert_eq!(endpoint("0F02000A:0050"), Some((ip("10.0.2.15"), 80)));
        assert_eq!(
            endpoint("00000000000000000000000001000000:0016"),
            Some((ip("::1"), 22))
        );
        assert_eq!(
            endpoint("B80D0120000000000000000001000000:01BB"),
            Some((ip("2001:db8::1"), 443))
        );
        assert_eq!(
            endpoint("0000000000000000FFFF00000100007F:0050"),
            Some((ip("127.0.0.1"), 80)),
            "an IPv4-mapped address is shown as IPv4"
        );
        for bad in [
            "",
            "0100007F",
            "0100007F:XYZ",
            "01007F:0050",
            "0100007G:0050",
        ] {
            assert_eq!(endpoint(bad), None, "{bad}");
        }
    }

    #[test]
    fn tcp_tables_keep_listening_rows_only() {
        assert_eq!(
            parse_net(TCP, Proto::Tcp),
            vec![
                socket(Proto::Tcp, "0.0.0.0", 22, 1001),
                socket(Proto::Tcp, "127.0.0.1", 5432, 1002),
                socket(Proto::Tcp, "10.0.2.15", 8080, 1004),
            ],
            "the established row 2 is left out"
        );
        assert_eq!(
            parse_net(TCP6, Proto::Tcp),
            vec![
                socket(Proto::Tcp, "::", 22, 2001),
                socket(Proto::Tcp, "::1", 8081, 2002),
                socket(Proto::Tcp, "127.0.0.1", 6379, 2003),
            ]
        );
        assert_eq!(
            parse_net(HEADER, Proto::Tcp),
            [] as [crate::listeners::Socket; 0]
        );
        assert_eq!(
            parse_net("garbage\n0: x y z\n", Proto::Tcp),
            [] as [crate::listeners::Socket; 0]
        );
    }

    #[test]
    fn udp_tables_keep_bound_unconnected_sockets_with_a_port() {
        assert_eq!(
            parse_net(UDP, Proto::Udp),
            vec![
                socket(Proto::Udp, "127.0.0.53", 53, 3001),
                socket(Proto::Udp, "0.0.0.0", 68, 3002),
            ],
            "a connected socket and a socket on port 0 are left out"
        );
        assert_eq!(
            parse_net(UDP6, Proto::Udp),
            vec![socket(Proto::Udp, "::", 5353, 4001)]
        );
    }

    #[test]
    fn scopes() {
        for (address, want) in [
            ("127.0.0.1", "loopback"),
            ("127.1.2.3", "loopback"),
            ("::1", "loopback"),
            ("0.0.0.0", "any"),
            ("::", "any"),
            ("10.1.2.3", "private"),
            ("172.16.0.1", "private"),
            ("192.168.1.10", "private"),
            ("169.254.1.1", "private"),
            ("100.100.1.1", "private"),
            ("fd00::1", "private"),
            ("fe80::1", "private"),
            ("8.8.8.8", "public"),
            ("172.32.0.1", "public"),
            ("2001:db8::1", "public"),
        ] {
            assert_eq!(scope(ip(address)), want, "{address}");
        }
    }

    #[test]
    fn cgroups_name_a_unit_or_a_container() {
        let id = "4f1c2b3a".repeat(8);
        let unit = |name: &str| Cgroup {
            unit: Some(name.into()),
            container: None,
        };
        let container = Cgroup {
            unit: None,
            container: Some(id.clone()),
        };
        assert_eq!(
            parse_cgroup("0::/system.slice/nginx.service\n"),
            unit("nginx.service")
        );
        assert_eq!(
            parse_cgroup("0::/system.slice/system-getty.slice/getty@tty1.service\n"),
            unit("getty@tty1.service")
        );
        assert_eq!(
            parse_cgroup(
                "12:memory:/system.slice/redis.service\n1:name=systemd:/system.slice/redis.service\n"
            ),
            unit("redis.service")
        );
        for text in [
            format!("0::/system.slice/docker-{id}.scope\n"),
            format!("12:pids:/docker/{id}\n1:name=systemd:/docker/{id}\n"),
            format!("0::/machine.slice/libpod-{id}.scope/container\n"),
            format!(
                "0::/kubepods.slice/kubepods-besteffort.slice/kubepods-besteffort-pod1.slice/cri-containerd-{id}.scope\n"
            ),
            format!(
                "0::/system.slice/containerd.service/kubepods-burstable-pod2.slice:cri-containerd:{id}\n"
            ),
            format!("0::/kubepods/burstable/pod3/crio-{id}.scope\n"),
        ] {
            assert_eq!(parse_cgroup(&text), container, "{text}");
        }
        // Controls: a user's session and the init scope are neither.
        assert_eq!(
            parse_cgroup("0::/user.slice/user-1000.slice/user@1000.service/app.slice/app.scope\n"),
            Cgroup::default()
        );
        assert_eq!(parse_cgroup("0::/init.scope\n"), Cgroup::default());
        assert_eq!(parse_cgroup(""), Cgroup::default());
    }

    #[test]
    fn owners_are_read_from_their_proc_files() {
        assert_eq!(socket_inode("socket:[12345]"), Some(12345));
        assert_eq!(socket_inode("pipe:[12345]"), None);
        assert_eq!(socket_inode("/dev/null"), None);
        assert_eq!(
            parse_cmdline("/usr/bin/app\0--password\0hunter2\0--port\08080\0").as_deref(),
            Some("/usr/bin/app --password *** --port 8080")
        );
        let script = parse_cmdline("/bin/sh\0-c\0mysqldump --password hunter2 shop\0").unwrap();
        assert!(!script.contains("hunter2"), "{script}");
        assert!(
            script.contains("mysqldump"),
            "the control word stays: {script}"
        );
        assert_eq!(parse_cmdline("\0"), None);
        assert_eq!(
            parse_uid("Name:\tnginx\nUid:\t33\t33\t33\t33\nGid:\t33\n"),
            Some(33)
        );
        assert_eq!(parse_uid("Name:\tx\n"), None);
        let users = parse_passwd(
            "# comment\nroot:x:0:0:root:/root:/bin/bash\nwww-data:x:33:33::/var/www:/usr/sbin/nologin\nbroken\n",
        );
        assert_eq!(users.get(&0).map(String::as_str), Some("root"));
        assert_eq!(users.get(&33).map(String::as_str), Some("www-data"));
        assert_eq!(users.len(), 2);
    }

    fn find<'a>(items: &'a [Item], key: &str) -> &'a Item {
        items
            .iter()
            .find(|item| item.key == key)
            .unwrap_or_else(|| panic!("no {key} in {items:?}"))
    }

    fn put_tables(root: &std::path::Path) {
        put(root, "/proc/net/tcp", TCP);
        put(root, "/proc/net/tcp6", TCP6);
        put(root, "/proc/net/udp", UDP);
        put(root, "/proc/net/udp6", UDP6);
    }

    #[tokio::test]
    async fn a_scan_merges_wildcards_and_keeps_the_rest() {
        let root = fixture("listeners-scan");
        put_tables(&root);
        let items = Listeners.scan(&Host::at(&root)).await.unwrap();
        let mut keys: Vec<&str> = items.iter().map(|item| item.key.as_str()).collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            vec![
                "listener:tcp/*:22",
                "listener:tcp/10.0.2.15:8080",
                "listener:tcp/127.0.0.1:5432",
                "listener:tcp/127.0.0.1:6379",
                "listener:tcp/[::1]:8081",
                "listener:udp/0.0.0.0:68",
                "listener:udp/127.0.0.53:53",
                "listener:udp/[::]:5353",
            ]
        );
        let ssh = find(&items, "listener:tcp/*:22");
        assert_eq!(ssh.name, ":22/tcp");
        assert_eq!(ssh.state, State::Running);
        assert_eq!(ssh.probe, "listeners");
        assert_eq!(
            serde_json::to_value(&ssh.attrs).unwrap(),
            json!({"proto": "tcp", "address": "*", "port": 22, "scope": "any"})
        );
        let mdns = find(&items, "listener:udp/[::]:5353");
        assert_eq!(mdns.text("address"), Some("::"));
        assert_eq!(
            mdns.text("scope"),
            Some("any"),
            "a lone wildcard keeps its address"
        );
        assert_eq!(
            find(&items, "listener:tcp/10.0.2.15:8080").text("scope"),
            Some("private")
        );
        assert!(
            items.iter().all(|item| item.links.is_empty()),
            "no owner, no link"
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn a_host_without_socket_tables_is_skipped() {
        let root = fixture("listeners-none");
        assert!(Listeners.scan(&Host::at(&root)).await.is_err());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn sockets_are_mapped_to_their_owners_through_descriptor_links() {
        use crate::testing::link;

        let root = fixture("listeners-owners");
        put_tables(&root);
        put(
            &root,
            "/etc/passwd",
            "root:x:0:0:root:/root:/bin/bash\nwww-data:x:33:33::/var/www:/usr/sbin/nologin\n",
        );
        // pid 20 is the parent that holds both wildcard sockets of port 22; pid 100 is a child
        // that holds one of them too. The lower pid owns them (20 sorts after 100 as text).
        let process = |pid: &str, comm: &str, cmdline: &str, uid: u32, cgroup: &str| {
            put(&root, &format!("/proc/{pid}/comm"), &format!("{comm}\n"));
            put(&root, &format!("/proc/{pid}/cmdline"), cmdline);
            put(
                &root,
                &format!("/proc/{pid}/status"),
                &format!("Name:\t{comm}\nUid:\t{uid}\t{uid}\t{uid}\t{uid}\n"),
            );
            put(&root, &format!("/proc/{pid}/cgroup"), cgroup);
            std::fs::create_dir_all(root.join(format!("proc/{pid}/fd"))).unwrap();
        };
        process(
            "20",
            "sshd",
            "/usr/sbin/sshd\0-D\0",
            0,
            "0::/system.slice/ssh.service\n",
        );
        link(&root, "/proc/20/exe", "/usr/sbin/sshd");
        link(&root, "/proc/20/fd/0", "/dev/null");
        link(&root, "/proc/20/fd/3", "socket:[1001]");
        link(&root, "/proc/20/fd/4", "socket:[2001]");
        process(
            "100",
            "sshd-session",
            "sshd: worker\0",
            0,
            "0::/system.slice/ssh.service\n",
        );
        link(&root, "/proc/100/fd/3", "socket:[1001]");
        // A web server whose binary was replaced on disk, with a secret on its command line.
        process(
            "300",
            "shop",
            "/srv/shop/bin/shop\0--password\0hunter2\0",
            33,
            "0::/system.slice/shop.service\n",
        );
        link(&root, "/proc/300/exe", "/srv/shop/bin/shop (deleted)");
        link(&root, "/proc/300/fd/7", "socket:[1004]");
        // A container's proxy.
        let id = "ab".repeat(32);
        process(
            "400",
            "redis-server",
            "redis-server *:6379\0",
            999,
            &format!("0::/system.slice/docker-{id}.scope\n"),
        );
        link(&root, "/proc/400/fd/5", "socket:[2003]");

        let items = Listeners.scan(&Host::at(&root)).await.unwrap();
        let ssh = find(&items, "listener:tcp/*:22");
        assert_eq!(
            serde_json::to_value(&ssh.attrs).unwrap(),
            json!({
                "proto": "tcp", "address": "*", "port": 22, "scope": "any",
                "process": {"comm": "sshd", "exe": "/usr/sbin/sshd", "command": "/usr/sbin/sshd -D", "user": "root"},
                "cgroup_unit": "ssh.service",
            })
        );
        assert_eq!(
            ssh.linked("owned_by").collect::<Vec<_>>(),
            vec!["unit:ssh.service"]
        );
        let shop = find(&items, "listener:tcp/10.0.2.15:8080");
        assert_eq!(
            shop.attrs["process"],
            json!({
                "comm": "shop",
                "exe": "/srv/shop/bin/shop",
                "exe_deleted": true,
                "command": "/srv/shop/bin/shop --password ***",
                "user": "www-data",
            })
        );
        let text = serde_json::to_string(&items).unwrap();
        assert!(!text.contains("hunter2"), "{text}");
        assert!(!text.contains("\"pid\""), "no pid is reported");
        let redis = find(&items, "listener:tcp/127.0.0.1:6379");
        assert_eq!(redis.text("cgroup_container"), Some(id.as_str()));
        assert_eq!(redis.text("cgroup_unit"), None);
        assert_eq!(
            redis.attrs["process"]["user"],
            json!("999"),
            "an unnamed uid stays a number"
        );
        assert_eq!(redis.links, [] as [ever_one_discovery_api::Link; 0]);
        // A socket nobody was found to hold has no owner.
        assert!(
            !find(&items, "listener:udp/0.0.0.0:68")
                .attrs
                .contains_key("process")
        );
        std::fs::remove_dir_all(&root).unwrap();
    }
}
