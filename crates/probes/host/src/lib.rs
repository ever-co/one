//! `ever-one-probe-host` — discovery probes for a Linux host (spec 080 / H59): service-manager
//! units, listening sockets with their owners, schedules, and processes under a process manager.
//!
//! Every probe **only reads files** of the host through [`Host`](ever_one_discovery_api::Host)
//! (under its root): no program is run, no socket is opened, nothing is written. A fact the host
//! does not expose is left out; a probe returns fewer items rather than fail, and
//! [`Skip`](ever_one_discovery_api::Skip) when what it reads is not there at all. Command lines are redacted
//! ([`redact::command_line`](ever_one_discovery_api::redact::command_line)), environments are
//! reduced to names ([`redact::variables`](ever_one_discovery_api::redact::variables)), and
//! attributes hold configuration only: no pid, uptime, counter or time of a last run.
//!
//! # What it emits
//!
//! Other crates (the refiners) rely on these names.
//!
//! | Probe id | Kind | Native name | Name | State |
//! |---|---|---|---|---|
//! | `units` ([`Units`]) | `unit` | `<name>.service` | `<name>` | running / stopped |
//! | `listeners` ([`Listeners`]) | `listener` | `<proto>/<address>:<port>` | `:<port>/<proto>` | running |
//! | `schedules` ([`Schedules`]) | `schedule` | `cron/<file>#<hash>`, `timer/<name>.timer` | command / `<name>` | unknown |
//! | `processes` ([`Managed`]) | `process` | `supervisor/<name>`, `pm2/<user>/<name>` | `<name>` | unknown |
//!
//! - **`unit`** attrs: `description`, `exec` (redacted), `program` (the executable's base name),
//!   `user`, `group`, `working_dir`, `env_files` (array of paths), `fragment` (the unit file's
//!   path), `origin` (`local`, `runtime` or `package`), `enabled` (bool), `type`, `restart`.
//! - **`listener`** attrs: `proto` (`tcp`, `udp`), `address` (`*` for a merged IPv4 and IPv6
//!   wildcard), `port` (number), `scope` (`loopback`, `any`, `private`, `public`), `process`
//!   (object: `comm`, `exe`, `exe_deleted` when true, `command` (redacted), `user`),
//!   `cgroup_unit`, `cgroup_container`. Link: `owned_by` → `unit:<cgroup_unit>`.
//! - **`schedule`** attrs, crontab lines and periodic scripts: `source`, `when`, `user`,
//!   `command` (redacted), `manager: "cron"`; timers: `source`, `when`, `unit`,
//!   `manager: "timer"`, and the link `starts` → `unit:<unit>`.
//! - **`process`** attrs, supervisor: `manager: "supervisor"`, `command` (redacted), `program`,
//!   `working_dir`, `user`, `autostart` (bool), `source`, `env` (names); PM2: `manager: "pm2"`,
//!   `script`, `working_dir`, `interpreter`, `exec_mode`, `instances`, `user`, `source`, `env`
//!   (names).
//!
//! An `env` entry is `{ "name": …, "secret": … }` as
//! [`redact::variable`](ever_one_discovery_api::redact::variable) makes it; no value ever is.

#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        reason = "assertions in tests are the point"
    )
)]

use std::sync::Arc;

use ever_one_discovery_api::ProbeSet;

mod ini;
pub mod listeners;
pub mod managed;
pub mod schedules;
mod text;
pub mod units;

pub use listeners::Listeners;
pub use managed::Managed;
pub use schedules::Schedules;
pub use units::Units;

/// The probes of this crate, in the order they run: `units`, `listeners`, `schedules`,
/// `processes`.
#[must_use]
pub fn probes() -> ProbeSet {
    ProbeSet::new()
        .with(Arc::new(Units))
        .with(Arc::new(Listeners))
        .with(Arc::new(Schedules))
        .with(Arc::new(Managed))
}

/// Fixtures of the tests: host roots as directories.
#[cfg(test)]
pub(crate) mod testing {
    use std::path::{Path, PathBuf};

    /// An empty directory for the test `name`.
    pub(crate) fn fixture(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("ever-one-probe-host-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Writes the host's file `path` under `root`.
    pub(crate) fn put(root: &Path, path: &str, text: &str) {
        let file = root.join(path.trim_start_matches('/'));
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, text).unwrap();
    }

    /// Makes the host's `path` under `root` a symbolic link to `target` (as the host names it).
    #[cfg(unix)]
    pub(crate) fn link(root: &Path, path: &str, target: &str) {
        let file = root.join(path.trim_start_matches('/'));
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(target, file).unwrap();
    }
}

#[cfg(test)]
mod tests {
    use ever_one_discovery_api::{Host, Inventory, ProbeReport, ProbeStatus, kinds};

    use super::probes;
    use crate::testing::{fixture, put};

    const SECRET: &str = "hunter2";

    /// A host with something of every kind, and a password in a unit, a crontab, a supervisor
    /// file and a PM2 dump.
    fn host(name: &str) -> std::path::PathBuf {
        let root = fixture(name);
        put(
            &root,
            "/etc/systemd/system/shop.service",
            "[Unit]\nDescription=Shop\n[Service]\n\
             ExecStart=/srv/shop/bin/shop --port 8080 --password hunter2\nUser=shop\n",
        );
        put(
            &root,
            "/etc/systemd/system/report.service",
            "[Service]\nType=oneshot\nExecStart=/srv/shop/bin/report\n",
        );
        put(
            &root,
            "/etc/systemd/system/report.timer",
            "[Timer]\nOnCalendar=*-*-* 03:00:00\n",
        );
        put(
            &root,
            "/sys/fs/cgroup/system.slice/shop.service/cgroup.procs",
            "300\n",
        );
        put(
            &root,
            "/proc/net/tcp",
            "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode\n\
             0: 00000000:1F90 00000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 5001 1 0000000000000000 100 0 0 10 0\n",
        );
        put(
            &root,
            "/proc/net/tcp6",
            "  sl  local_address                         remote_address                        st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode\n\
             0: 00000000000000000000000000000000:1F90 00000000000000000000000000000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 5002 1 0000000000000000 100 0 0 10 0\n",
        );
        put(
            &root,
            "/etc/crontab",
            "30 2 * * * root mysqldump -u root --password hunter2 shop > /backup/shop.sql\n",
        );
        put(
            &root,
            "/etc/supervisor/conf.d/queue.conf",
            "[program:queue]\ncommand=/usr/bin/php artisan queue:work --password=hunter2\n\
             environment=DB_PASSWORD=\"hunter2\",APP_ENV=production\n",
        );
        put(
            &root,
            "/home/deploy/.pm2/dump.pm2",
            r#"[{"name": "api", "pm_exec_path": "/home/deploy/api/main.js",
                "DB_PASSWORD": "hunter2", "args": ["--password", "hunter2"],
                "env": {"DB_PASSWORD": "hunter2", "PORT": "3000"}}]"#,
        );
        root
    }

    #[cfg(unix)]
    fn hold_the_sockets(root: &std::path::Path) {
        use crate::testing::link;

        put(root, "/proc/300/comm", "shop\n");
        put(
            root,
            "/proc/300/cmdline",
            "/srv/shop/bin/shop\0--port\08080\0--password\0hunter2\0",
        );
        put(
            root,
            "/proc/300/status",
            "Name:\tshop\nUid:\t1000\t1000\t1000\t1000\n",
        );
        put(root, "/proc/300/cgroup", "0::/system.slice/shop.service\n");
        put(root, "/etc/passwd", "shop:x:1000:1000::/srv/shop:/bin/sh\n");
        link(root, "/proc/300/fd/3", "socket:[5001]");
        link(root, "/proc/300/fd/4", "socket:[5002]");
    }

    async fn scan(host: &Host) -> (Vec<ProbeReport>, Vec<ever_one_discovery_api::Item>) {
        let mut reports = Vec::new();
        let mut items = Vec::new();
        for probe in probes().probes() {
            let found = probe.scan(host).await.unwrap();
            reports.push(ProbeReport {
                id: probe.id().to_owned(),
                version: probe.version(),
                status: ProbeStatus::Ok,
                items: u32::try_from(found.len()).unwrap(),
                took_ms: 0,
                note: None,
            });
            items.extend(found);
        }
        (reports, items)
    }

    #[test]
    fn the_probes_run_in_order() {
        assert_eq!(
            probes().ids(),
            vec!["units", "listeners", "schedules", "processes"]
        );
    }

    #[tokio::test]
    async fn no_secret_value_leaves_the_host() {
        let root = host("secrets");
        #[cfg(unix)]
        hold_the_sockets(&root);
        let host = Host::at(&root);
        // Known-good control: the secret is in every file the probes read.
        for path in [
            "/etc/systemd/system/shop.service",
            "/etc/crontab",
            "/etc/supervisor/conf.d/queue.conf",
            "/home/deploy/.pm2/dump.pm2",
        ] {
            assert!(host.read(path).unwrap().contains(SECRET), "{path}");
        }
        let (_, items) = scan(&host).await;
        let text = serde_json::to_string(&items).unwrap();
        assert!(!text.contains(SECRET), "{text}");
        // ... and the items that would carry it are there, with the names kept.
        for kept in [
            "/srv/shop/bin/shop --port 8080 --password ***",
            "mysqldump -u root --password *** shop > /backup/shop.sql",
            "--password=***",
            "DB_PASSWORD",
            "APP_ENV",
        ] {
            assert!(text.contains(kept), "{kept} in {text}");
        }
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn every_probe_on_one_host_makes_a_valid_inventory() {
        let root = host("end-to-end");
        #[cfg(unix)]
        hold_the_sockets(&root);
        let (reports, items) = scan(&Host::at(&root)).await;
        let inventory = Inventory::assemble(1, 2, reports, items)
            .validate()
            .unwrap();
        let count = |kind| inventory.of_kind(kind).count();
        assert_eq!(count(kinds::UNIT), 2);
        assert_eq!(count(kinds::LISTENER), 1, "IPv4 and IPv6 wildcards are one");
        assert_eq!(count(kinds::SCHEDULE), 2);
        assert_eq!(count(kinds::PROCESS), 2);
        let timer = inventory.item("schedule:timer/report.timer").unwrap();
        assert_eq!(
            timer.linked("starts").collect::<Vec<_>>(),
            vec!["unit:report.service"],
            "a link to a unit of the inventory survives"
        );
        let listener = inventory.item("listener:tcp/*:8080").unwrap();
        assert!(!listener.fingerprint.is_empty());
        #[cfg(unix)]
        assert_eq!(
            listener.linked("owned_by").collect::<Vec<_>>(),
            vec!["unit:shop.service"]
        );
        // A second scan of the same host has the same fingerprints.
        let (reports, items) = scan(&Host::at(&root)).await;
        let again = Inventory::assemble(3, 4, reports, items)
            .validate()
            .unwrap();
        let prints = |inv: &Inventory| {
            inv.items
                .iter()
                .map(|item| item.fingerprint.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(prints(&inventory), prints(&again));
        std::fs::remove_dir_all(&root).unwrap();
    }
}
