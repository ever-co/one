//! The [`Units`] probe: services of the host's service manager (systemd), read from their unit
//! files.

use std::collections::BTreeSet;

use async_trait::async_trait;
use ever_one_discovery_api::{Host, Item, Probe, Skip, State, kinds};
use serde_json::Value;

use crate::ini;
use crate::text::{MAX_TEXT, basename, clip, command, found_by, name, program, some_text, stem};

/// The most units one scan reports.
pub const MAX_UNITS: usize = 2_000;

/// The most `EnvironmentFile=` paths kept of one unit.
const MAX_ENV_FILES: usize = 32;

/// Where unit files live, in the service manager's order of precedence, with the origin each
/// place gives a unit.
const PLACES: &[(&str, &str)] = &[
    ("/etc/systemd/system", "local"),
    ("/run/systemd/system", "runtime"),
    ("/usr/lib/systemd/system", "package"),
    ("/lib/systemd/system", "package"),
];

/// Where the processes of a running unit are, for cgroup v2, the hybrid layout and cgroup v1.
const CGROUP_SLICES: &[&str] = &[
    "/sys/fs/cgroup/system.slice",
    "/sys/fs/cgroup/unified/system.slice",
    "/sys/fs/cgroup/systemd/system.slice",
];

/// Units that are part of the operating system (or the engine and agent other probes report),
/// matched on the unit's name without `.service`: a name **starting with** one of these.
pub const PLUMBING_PREFIXES: &[&str] = &[
    "systemd-",
    "dbus-",
    "getty@",
    "serial-getty@",
    "user@",
    "user-runtime-dir@",
    "cloud-",
    "initrd-",
    "kmod-",
    "lvm2-",
    "ever-",
    "apt-daily",
    "NetworkManager",
    "plymouth",
    "e2scrub",
    "grub",
    "snapd",
    "packagekit",
    "fwupd",
    "secureboot",
    "kdump",
];

/// Units that are part of the operating system, matched on the unit's **whole** name without
/// `.service` (so `docker` is plumbing and `docker-shop` is not). The container engine itself is
/// reported by the engine probe.
pub const PLUMBING_NAMES: &[&str] = &[
    "dbus",
    "ssh",
    "sshd",
    "cron",
    "crond",
    "rsyslog",
    "networkd-dispatcher",
    "polkit",
    "udisks2",
    "unattended-upgrades",
    "apparmor",
    "ufw",
    "multipathd",
    "irqbalance",
    "chrony",
    "chronyd",
    "ModemManager",
    "accounts-daemon",
    "qemu-guest-agent",
    "thermald",
    "atd",
    "auditd",
    "firewalld",
    "tuned",
    "emergency",
    "rescue",
    "ldconfig",
    "console-setup",
    "keyboard-setup",
    "fstrim",
    "logrotate",
    "man-db",
    "dpkg-db-backup",
    "motd-news",
    "blk-availability",
    "dm-event",
    "iscsi",
    "iscsid",
    "open-iscsi",
    "containerd",
    "docker",
];

/// Whether the unit named `name` (without `.service`) is operating-system plumbing.
#[must_use]
pub fn plumbing(name: &str) -> bool {
    PLUMBING_NAMES.contains(&name)
        || PLUMBING_PREFIXES
            .iter()
            .any(|prefix| name.starts_with(prefix))
}

/// Services of the service manager (probe id `units`), as items of kind [`kinds::UNIT`].
///
/// - **Where:** `*.service` files in `/etc/systemd/system` (origin `local`),
///   `/run/systemd/system` (`runtime`), `/usr/lib/systemd/system` and `/lib/systemd/system`
///   (`package`). A name found in several places is taken from the first. Template files
///   (`name@.service`) are skipped, and so are aliases (a link whose target has another name).
///   A unit masked by a link to `/dev/null` is not reported, and its package file is not either.
/// - **Which:** every `local` and `runtime` unit; a `package` unit only when it runs or is
///   enabled; never a unit named in [`PLUMBING_NAMES`] or starting with one of
///   [`PLUMBING_PREFIXES`] (Ever One's own `ever-*` units are plumbing, so no item is `managed`).
/// - **Enabled:** an entry of the unit's name in a `/etc/systemd/system/*.wants/` or
///   `*.requires/` directory (the link `systemctl enable` makes).
/// - **State:** [`State::Running`] when the unit's cgroup (`system.slice/<unit>` under
///   `/sys/fs/cgroup`, `/sys/fs/cgroup/unified` or `/sys/fs/cgroup/systemd`) lists a process in
///   `cgroup.procs` or says `populated 1` in `cgroup.events`; [`State::Stopped`] otherwise. A scan
///   of files cannot tell a failed unit from a stopped one, so this probe never says
///   [`State::Failed`]. Drop-in files (`<unit>.d/*.conf`) are not merged.
/// - **Bounds:** at most [`MAX_UNITS`] units, 2,000 entries per directory, strings of at most
///   500 characters.
#[derive(Debug, Clone, Copy, Default)]
pub struct Units;

/// The facts of one unit file.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct UnitFile {
    /// `[Unit] Description=`.
    pub(crate) description: Option<String>,
    /// The first `[Service] ExecStart=`, without its special prefixes.
    pub(crate) exec_start: Option<String>,
    /// `[Service] WorkingDirectory=`, without a leading `-`.
    pub(crate) working_dir: Option<String>,
    /// `[Service] User=`.
    pub(crate) user: Option<String>,
    /// `[Service] Group=`.
    pub(crate) group: Option<String>,
    /// Every `[Service] EnvironmentFile=` path, without a leading `-`.
    pub(crate) env_files: Vec<String>,
    /// `[Service] Type=`.
    pub(crate) service_type: Option<String>,
    /// `[Service] Restart=`.
    pub(crate) restart: Option<String>,
}

/// The facts of the unit file `text`. Single-valued settings take their last assignment (as the
/// service manager does); `ExecStart=` takes its first, and an empty assignment resets it and the
/// list of environment files.
pub(crate) fn parse_unit(text: &str) -> UnitFile {
    let mut unit = UnitFile::default();
    for entry in ini::parse(text) {
        let value = entry.value.as_str();
        let single = || some_text(value, MAX_TEXT);
        match (entry.section.as_str(), entry.key.as_str()) {
            ("Unit", "Description") => unit.description = single(),
            ("Service", "ExecStart") => {
                if value.is_empty() {
                    unit.exec_start = None;
                } else if unit.exec_start.is_none() {
                    unit.exec_start = some_text(strip_exec_prefixes(value), usize::MAX);
                }
            }
            ("Service", "WorkingDirectory") => {
                unit.working_dir = some_text(value.trim_start_matches('-'), MAX_TEXT);
            }
            ("Service", "User") => unit.user = single(),
            ("Service", "Group") => unit.group = single(),
            ("Service", "EnvironmentFile") => {
                if value.is_empty() {
                    unit.env_files.clear();
                } else if unit.env_files.len() < MAX_ENV_FILES
                    && let Some(path) = some_text(value.trim_start_matches('-'), MAX_TEXT)
                {
                    unit.env_files.push(path);
                }
            }
            ("Service", "Type") => unit.service_type = single(),
            ("Service", "Restart") => unit.restart = single(),
            _ => {}
        }
    }
    unit
}

/// `ExecStart=` without the prefixes that change how the command runs (`-`, `@`, `+`, `!`, `!!`,
/// `:`), in any combination.
pub(crate) fn strip_exec_prefixes(value: &str) -> &str {
    value
        .trim_start_matches(['-', '@', '+', '!', ':'])
        .trim_start()
}

#[async_trait]
impl Probe for Units {
    fn id(&self) -> &'static str {
        "units"
    }

    async fn scan(&self, host: &Host) -> Result<Vec<Item>, Skip> {
        if !PLACES.iter().any(|(dir, _)| host.is_dir(dir)) {
            return Err(Skip::because("no systemd unit directory"));
        }
        let enabled = enabled_units(host);
        let mut seen = BTreeSet::new();
        let mut items = Vec::new();
        'places: for (dir, origin) in PLACES {
            for name in host.list(dir) {
                if items.len() >= MAX_UNITS {
                    break 'places;
                }
                let Some(short) = stem(&name, ".service") else {
                    continue;
                };
                if short.ends_with('@') || !seen.insert(name.clone()) {
                    continue;
                }
                let path = format!("{dir}/{name}");
                if let Some(target) = host.link_target(&path)
                    && (masked(&target) || basename(&target) != name)
                {
                    continue;
                }
                if plumbing(short) {
                    continue;
                }
                let Some(text) = host.read(&path) else {
                    continue;
                };
                let running = running(host, &name);
                let is_enabled = enabled.contains(&name);
                if *origin == "package" && !running && !is_enabled {
                    continue;
                }
                let found = Found {
                    name: &name,
                    short,
                    path: &path,
                    origin,
                    running,
                    enabled: is_enabled,
                };
                items.push(found.item(&parse_unit(&text)));
            }
        }
        Ok(found_by(items, self.id()))
    }
}

/// A unit file the probe reports.
struct Found<'a> {
    name: &'a str,
    short: &'a str,
    path: &'a str,
    origin: &'a str,
    running: bool,
    enabled: bool,
}

impl Found<'_> {
    fn item(&self, unit: &UnitFile) -> Item {
        let exec = unit.exec_start.as_deref();
        let env_files: Vec<Value> = unit
            .env_files
            .iter()
            .map(|path| Value::from(path.as_str()))
            .collect();
        let state = if self.running {
            State::Running
        } else {
            State::Stopped
        };
        Item::new(kinds::UNIT, self.name, name(self.short, self.name))
            .in_state(state)
            .attr("description", unit.description.clone())
            .attr("exec", exec.map(|text| command(text, MAX_TEXT)))
            .attr("program", exec.and_then(program))
            .attr("user", unit.user.clone())
            .attr("group", unit.group.clone())
            .attr("working_dir", unit.working_dir.clone())
            .attr(
                "env_files",
                (!env_files.is_empty()).then_some(Value::Array(env_files)),
            )
            .attr("fragment", clip(self.path, MAX_TEXT))
            .attr("origin", self.origin)
            .attr("enabled", self.enabled)
            .attr("type", unit.service_type.clone())
            .attr("restart", unit.restart.clone())
    }
}

/// Whether a link target is `/dev/null` (a masked unit).
fn masked(target: &str) -> bool {
    target == "/dev/null" || target.ends_with("/dev/null")
}

/// The names in every `/etc/systemd/system/*.wants/` and `*.requires/` directory.
fn enabled_units(host: &Host) -> BTreeSet<String> {
    let mut names = BTreeSet::new();
    for dir in host.list("/etc/systemd/system") {
        if stem(&dir, ".wants").is_some() || stem(&dir, ".requires").is_some() {
            names.extend(host.list(&format!("/etc/systemd/system/{dir}")));
        }
    }
    names
}

/// Whether the cgroup of the unit `name` holds a process.
fn running(host: &Host, name: &str) -> bool {
    CGROUP_SLICES.iter().any(|slice| {
        let dir = format!("{slice}/{name}");
        host.read(&format!("{dir}/cgroup.procs"))
            .is_some_and(|procs| !procs.trim().is_empty())
            || host
                .read(&format!("{dir}/cgroup.events"))
                .is_some_and(|events| populated(&events))
    })
}

/// Whether a `cgroup.events` file says the cgroup or one below it holds a process.
pub(crate) fn populated(events: &str) -> bool {
    events
        .lines()
        .any(|line| line.split_whitespace().eq(["populated", "1"]))
}

#[cfg(test)]
mod tests {
    use ever_one_discovery_api::{Host, Item, Probe, State};
    use serde_json::json;

    use super::{UnitFile, Units, parse_unit, plumbing, populated, strip_exec_prefixes};
    use crate::testing::{fixture, put};

    fn find<'a>(items: &'a [Item], key: &str) -> Option<&'a Item> {
        items.iter().find(|item| item.key == key)
    }

    #[test]
    fn a_unit_file_with_continuations_comments_and_prefixes() {
        let text = "[Unit]\n\
                    Description=Shop API\n\
                    # User=not-this-one\n\
                    User=wrong-section\n\
                    [Service]\n\
                    Type=simple\n\
                    ExecStart=-!!/usr/bin/shop serve \\\n\
                    ; a comment inside the continuation\n\
                    \x20   --port 8080\n\
                    ExecStart=/usr/bin/second\n\
                    WorkingDirectory=-/srv/shop\n\
                    User=shop\n\
                    Group=www\n\
                    EnvironmentFile=-/etc/default/shop\n\
                    EnvironmentFile=/etc/shop.env\n\
                    Restart=on-failure\n\
                    Restart=always\n\
                    [Install]\n\
                    WantedBy=multi-user.target\n";
        assert_eq!(
            parse_unit(text),
            UnitFile {
                description: Some("Shop API".into()),
                exec_start: Some("/usr/bin/shop serve  --port 8080".into()),
                working_dir: Some("/srv/shop".into()),
                user: Some("shop".into()),
                group: Some("www".into()),
                env_files: vec!["/etc/default/shop".into(), "/etc/shop.env".into()],
                service_type: Some("simple".into()),
                restart: Some("always".into()),
            }
        );
    }

    #[test]
    fn an_empty_assignment_resets_exec_start_and_environment_files() {
        let unit = parse_unit(
            "[Service]\nExecStart=/old\nExecStart=\nExecStart=/new\n\
             EnvironmentFile=/a\nEnvironmentFile=\nEnvironmentFile=/b\n",
        );
        assert_eq!(unit.exec_start.as_deref(), Some("/new"));
        assert_eq!(unit.env_files, vec!["/b".to_owned()]);
        assert_eq!(parse_unit("").exec_start, None);
    }

    #[test]
    fn exec_prefixes_are_stripped() {
        for (raw, bare) in [
            ("-/bin/a", "/bin/a"),
            ("@/bin/a a0", "/bin/a a0"),
            ("+/bin/a", "/bin/a"),
            ("!/bin/a", "/bin/a"),
            ("!!/bin/a", "/bin/a"),
            (":/bin/a", "/bin/a"),
            ("-@:/bin/a", "/bin/a"),
            ("/bin/a -x", "/bin/a -x"),
        ] {
            assert_eq!(strip_exec_prefixes(raw), bare, "{raw}");
        }
    }

    #[test]
    fn plumbing_is_matched_by_prefix_or_whole_name() {
        for name in [
            "systemd-journald",
            "getty@tty1",
            "ssh",
            "sshd",
            "docker",
            "containerd",
            "ever-agent",
            "apt-daily-upgrade",
            "NetworkManager-wait-online",
            "snapd.seeded",
        ] {
            assert!(plumbing(name), "{name}");
        }
        for name in ["shop", "docker-shop", "ssh-tunnel", "cronicle", "my-docker"] {
            assert!(!plumbing(name), "{name}");
        }
    }

    #[test]
    fn cgroup_events_say_whether_a_cgroup_is_populated() {
        assert!(populated("populated 1\nfrozen 0\n"));
        assert!(!populated("populated 0\nfrozen 0\n"));
        assert!(!populated(""));
    }

    const SHOP: &str = "[Unit]\nDescription=Shop\n[Service]\n\
                        ExecStart=/usr/bin/node /srv/shop/server.js --port 3000\n\
                        User=shop\nWorkingDirectory=/srv/shop\n\
                        EnvironmentFile=-/etc/shop.env\nRestart=always\n";

    fn host_with_units(name: &str) -> std::path::PathBuf {
        let root = fixture(name);
        // Local: reported whatever its state; the same name in a package directory is ignored.
        put(&root, "/etc/systemd/system/shop.service", SHOP);
        put(
            &root,
            "/lib/systemd/system/shop.service",
            "[Unit]\nDescription=Packaged shop\n",
        );
        // Local plumbing is hidden; a local unit of the same shape and another name is not.
        put(&root, "/etc/systemd/system/ssh.service", SHOP);
        put(&root, "/etc/systemd/system/docker-shop.service", SHOP);
        // A template is not a unit.
        put(&root, "/etc/systemd/system/worker@.service", SHOP);
        put(&root, "/etc/systemd/system/notes.txt", "not a unit");
        // Runtime: reported, stopped.
        put(
            &root,
            "/run/systemd/system/transient.service",
            "[Service]\nExecStart=/bin/sleep 600\n",
        );
        // Package: running (cgroup v2), enabled, running through cgroup v1 or a populated
        // child cgroup, and one that is neither.
        put(
            &root,
            "/usr/lib/systemd/system/nginx.service",
            "[Unit]\nDescription=nginx\n[Service]\nType=forking\n\
             ExecStart=/usr/sbin/nginx -g 'daemon on;'\n",
        );
        put(
            &root,
            "/sys/fs/cgroup/system.slice/nginx.service/cgroup.procs",
            "812\n813\n",
        );
        put(
            &root,
            "/usr/lib/systemd/system/redis-server.service",
            "[Service]\nExecStart=/usr/bin/redis-server /etc/redis/redis.conf\n",
        );
        // An entry in a `.wants` directory (a link on a real host) enables it.
        put(
            &root,
            "/etc/systemd/system/multi-user.target.wants/redis-server.service",
            "",
        );
        put(
            &root,
            "/usr/lib/systemd/system/legacy.service",
            "[Service]\nExecStart=/opt/legacy/run\n",
        );
        put(
            &root,
            "/sys/fs/cgroup/systemd/system.slice/legacy.service/cgroup.procs",
            "40\n",
        );
        put(
            &root,
            "/usr/lib/systemd/system/delegated.service",
            "[Service]\nExecStart=/opt/delegated/run\n",
        );
        put(
            &root,
            "/sys/fs/cgroup/system.slice/delegated.service/cgroup.events",
            "populated 1\nfrozen 0\n",
        );
        put(
            &root,
            "/sys/fs/cgroup/system.slice/delegated.service/cgroup.procs",
            "",
        );
        put(
            &root,
            "/usr/lib/systemd/system/idle.service",
            "[Service]\nExecStart=/opt/idle/run\n",
        );
        put(
            &root,
            "/sys/fs/cgroup/system.slice/idle.service/cgroup.procs",
            "\n",
        );
        // Package plumbing that runs is still hidden.
        put(
            &root,
            "/usr/lib/systemd/system/systemd-journald.service",
            "[Service]\nExecStart=/lib/systemd/systemd-journald\n",
        );
        put(
            &root,
            "/sys/fs/cgroup/system.slice/systemd-journald.service/cgroup.procs",
            "300\n",
        );
        root
    }

    #[tokio::test]
    async fn a_scan_reports_local_runtime_and_running_or_enabled_package_units() {
        let root = host_with_units("units-scan");
        let items = Units.scan(&Host::at(&root)).await.unwrap();
        let mut keys: Vec<&str> = items.iter().map(|item| item.key.as_str()).collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            vec![
                "unit:delegated.service",
                "unit:docker-shop.service",
                "unit:legacy.service",
                "unit:nginx.service",
                "unit:redis-server.service",
                "unit:shop.service",
                "unit:transient.service",
            ]
        );

        let shop = find(&items, "unit:shop.service").unwrap();
        assert_eq!(shop.name, "shop");
        assert_eq!(shop.probe, "units");
        assert_eq!(shop.state, State::Stopped);
        assert_eq!(
            serde_json::to_value(&shop.attrs).unwrap(),
            json!({
                "description": "Shop",
                "exec": "/usr/bin/node /srv/shop/server.js --port 3000",
                "program": "node",
                "user": "shop",
                "working_dir": "/srv/shop",
                "env_files": ["/etc/shop.env"],
                "fragment": "/etc/systemd/system/shop.service",
                "origin": "local",
                "enabled": false,
                "restart": "always",
            })
        );

        let nginx = find(&items, "unit:nginx.service").unwrap();
        assert_eq!(nginx.state, State::Running);
        assert_eq!(nginx.text("origin"), Some("package"));
        assert_eq!(nginx.text("program"), Some("nginx"));
        assert_eq!(nginx.text("type"), Some("forking"));
        let redis = find(&items, "unit:redis-server.service").unwrap();
        assert_eq!(
            (redis.state, redis.attrs["enabled"].clone()),
            (State::Stopped, json!(true))
        );
        assert_eq!(
            find(&items, "unit:legacy.service").unwrap().state,
            State::Running
        );
        assert_eq!(
            find(&items, "unit:delegated.service").unwrap().state,
            State::Running
        );
        assert_eq!(
            find(&items, "unit:transient.service")
                .unwrap()
                .text("origin"),
            Some("runtime")
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn a_host_without_unit_directories_is_skipped() {
        let root = fixture("units-none");
        assert!(Units.scan(&Host::at(&root)).await.is_err());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn links_enable_mask_alias_and_link_units() {
        use crate::testing::link;

        let root = fixture("units-links");
        put(&root, "/lib/systemd/system/redis-server.service", SHOP);
        put(&root, "/lib/systemd/system/nginx.service", SHOP);
        put(&root, "/opt/app/app.service", SHOP);
        // Enabled by the link `systemctl enable` makes.
        link(
            &root,
            "/etc/systemd/system/multi-user.target.wants/redis-server.service",
            "/lib/systemd/system/redis-server.service",
        );
        // Masked: neither the mask nor the package file is reported, even when enabled.
        link(&root, "/etc/systemd/system/nginx.service", "/dev/null");
        link(
            &root,
            "/etc/systemd/system/multi-user.target.wants/nginx.service",
            "/lib/systemd/system/nginx.service",
        );
        // An alias is not a unit of its own.
        link(
            &root,
            "/etc/systemd/system/redis.service",
            "/lib/systemd/system/redis-server.service",
        );
        // A linked unit (`systemctl link`) is read through its link.
        link(
            &root,
            "/etc/systemd/system/app.service",
            "/opt/app/app.service",
        );

        let items = Units.scan(&Host::at(&root)).await.unwrap();
        let mut keys: Vec<&str> = items.iter().map(|item| item.key.as_str()).collect();
        keys.sort_unstable();
        assert_eq!(keys, vec!["unit:app.service", "unit:redis-server.service"]);
        let redis = find(&items, "unit:redis-server.service").unwrap();
        assert_eq!(redis.attrs["enabled"], json!(true));
        let app = find(&items, "unit:app.service").unwrap();
        assert_eq!(app.text("origin"), Some("local"));
        assert_eq!(app.text("program"), Some("node"));
        std::fs::remove_dir_all(&root).unwrap();
    }
}
