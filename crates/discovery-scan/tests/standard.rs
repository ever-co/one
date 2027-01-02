//! The standard scan on one fixture host (spec 080 / H59, A-H59-4): every family together gives
//! the picture a person wants: which site reaches which service, what each thing is for, what to
//! read first; and no secret value leaves the host.
#![cfg(all(
    feature = "engine",
    feature = "host",
    feature = "web",
    feature = "roles"
))]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "assertions in tests are the point"
)]

use std::path::{Path, PathBuf};

use ever_one_discovery_api::inventory::{Inventory, Item, ProbeStatus, State, rel};
use ever_one_discovery_api::{Host, ScanRequest, Scanner, kinds};
use ever_one_discovery_scan::{StandardScanner, standard, table};

fn put(root: &Path, path: &str, text: &str) {
    let file = root.join(path.trim_start_matches('/'));
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(file, text).unwrap();
}

/// A small server: a web app as a unit somebody wrote, nginx from a package in front of it, a
/// crontab. Two secrets are planted where people really put them.
fn host(name: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!("ever-one-scan-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    put(
        &root,
        "/etc/systemd/system/shop.service",
        "[Unit]\nDescription=Shop API\n\n[Service]\nExecStart=/srv/shop/bin/shop --port 3000 --db-password hunter2-sentinel\nUser=shop\nWorkingDirectory=/srv/shop\nRestart=always\n",
    );
    put(
        &root,
        "/sys/fs/cgroup/system.slice/shop.service/cgroup.procs",
        "4242\n",
    );
    put(
        &root,
        "/usr/lib/systemd/system/nginx.service",
        "[Unit]\nDescription=A high performance web server\n\n[Service]\nType=forking\nExecStart=/usr/sbin/nginx -g 'daemon on; master_process on;'\n",
    );
    put(
        &root,
        "/sys/fs/cgroup/system.slice/nginx.service/cgroup.procs",
        "900\n901\n",
    );
    put(
        &root,
        "/etc/systemd/system/multi-user.target.wants/nginx.service",
        "",
    );
    put(
        &root,
        "/proc/net/tcp",
        "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode\n   0: 0100007F:0BB8 00000000:0000 0A 00000000:00000000 00:00000000 00000000  1001        0 12345 1 0000000000000000 100 0 0 10 0\n   1: 00000000:01BB 00000000:0000 0A 00000000:00000000 00:00000000 00000000     0        0 22222 1 0000000000000000 100 0 0 10 0\n",
    );
    put(
        &root,
        "/etc/nginx/nginx.conf",
        "events {}\nhttp {\n  server {\n    listen 443 ssl;\n    server_name shop.example www.shop.example;\n    location / { proxy_pass http://127.0.0.1:3000; }\n  }\n}\n",
    );
    put(
        &root,
        "/etc/crontab",
        "SHELL=/bin/sh\n0 3 * * * root /usr/local/bin/backup.sh --token cron-sentinel-value\n",
    );
    put(
        &root,
        "/etc/passwd",
        "root:x:0:0:root:/root:/bin/sh\nshop:x:1001:1001::/srv/shop:/bin/sh\n",
    );
    root
}

async fn scan(root: &Path) -> Inventory {
    StandardScanner::new(standard(), Host::at(root))
        .scan(&ScanRequest::default())
        .await
}

fn of<'a>(inventory: &'a Inventory, kind: &'a str) -> Vec<&'a Item> {
    inventory.of_kind(kind).collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_standard_scan_draws_the_picture_of_a_small_server() {
    let root = host("picture");
    let inventory = scan(&root).await;

    // Every probe reported; the engine is not on this host and says so; nothing failed.
    let status = |id: &str| {
        inventory
            .probes
            .iter()
            .find(|r| r.id == id)
            .map(|r| r.status)
    };
    assert_eq!(status("engine"), Some(ProbeStatus::Skipped));
    for id in ["units", "listeners", "schedules", "sites.nginx"] {
        assert_eq!(status(id), Some(ProbeStatus::Ok), "{id}");
    }
    assert!(
        inventory
            .probes
            .iter()
            .all(|r| r.status != ProbeStatus::Failed)
    );

    // The units, with what they are for.
    let shop = inventory
        .item("unit:shop.service")
        .expect("the unit somebody wrote");
    assert_eq!(shop.state, State::Running);
    assert_eq!(shop.role.as_ref().unwrap().class, "app");
    let nginx = inventory
        .item("unit:nginx.service")
        .expect("the enabled, running package unit");
    assert_eq!(
        nginx.role.as_ref().unwrap().product.as_deref(),
        Some("nginx")
    );

    // The site, routed to the port its upstream names, in its proxy's state.
    let sites = of(&inventory, kinds::SITE);
    assert_eq!(sites.len(), 1);
    let site = sites[0];
    assert_eq!(site.name, "shop.example");
    assert_eq!(site.state, State::Running, "nginx runs, so its site is up");
    let app_port = of(&inventory, kinds::LISTENER)
        .into_iter()
        .find(|l| l.attrs["port"] == 3000)
        .expect("the app's port");
    assert!(site.linked(rel::ROUTES_TO).any(|to| to == app_port.key));

    // The port the world can reach carries a note; the loopback one does not (the control).
    let public = of(&inventory, kinds::LISTENER)
        .into_iter()
        .find(|l| l.attrs["port"] == 443)
        .expect("the public port");
    assert!(public.notes.iter().any(|note| note.code == "port.public"));
    assert_eq!(app_port.notes, Vec::<ever_one_discovery_api::Note>::new());
    // Spec 080: every listener's verdict. Nothing read the firewall, so the wildcard is not checked
    // (`unknown`, which keeps the note), and the loopback port is `local`.
    assert_eq!(public.attrs["exposure"], "unknown");
    let note = public
        .notes
        .iter()
        .find(|note| note.code == "port.public")
        .unwrap();
    assert_eq!(note.data["exposure"], "unknown");
    assert_eq!(app_port.attrs["exposure"], "local");

    // The schedule.
    let schedules = of(&inventory, kinds::SCHEDULE);
    assert_eq!(schedules.len(), 1);
    assert_eq!(schedules[0].attrs["when"], "0 3 * * *");

    // Names, never values: both planted secrets are gone, their option names are there.
    let wire = serde_json::to_string(&inventory).unwrap();
    for secret in ["hunter2-sentinel", "cron-sentinel-value"] {
        assert!(!wire.contains(secret), "{secret} left the host");
    }
    assert!(wire.contains("--db-password") && wire.contains("--token"));

    // What a platform would accept, and what a person would read.
    let checked = inventory.clone().validate().expect("a valid inventory");
    assert_eq!(checked.items.len(), inventory.items.len());
    let text = table(&inventory, &ever_one_discovery_api::ItemKinds::new());
    assert!(text.contains("Sites (1)") && text.contains("shop.example"));
    assert!(!text.contains("hunter2-sentinel"));

    // Scanning changed nothing: a second scan sees the same facts.
    let again = scan(&root).await;
    let prints = |i: &Inventory| {
        i.items
            .iter()
            .map(|x| (x.key.clone(), x.fingerprint.clone()))
            .collect::<Vec<_>>()
    };
    assert_eq!(prints(&inventory), prints(&again));
    std::fs::remove_dir_all(&root).unwrap();
}

/// With the process table readable (links under `/proc/<pid>/fd`), the chain is complete: the
/// site reaches the unit that holds the port, and the unit knows which site serves it.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_site_reaches_the_unit_behind_its_upstream() {
    let root = host("chain");
    std::fs::create_dir_all(root.join("proc/4242/fd")).unwrap();
    std::os::unix::fs::symlink("socket:[12345]", root.join("proc/4242/fd/7")).unwrap();
    put(&root, "/proc/4242/comm", "shop\n");
    put(
        &root,
        "/proc/4242/cmdline",
        "/srv/shop/bin/shop\x00--port\x003000\x00--db-password\x00hunter2-sentinel\x00",
    );
    put(
        &root,
        "/proc/4242/cgroup",
        "0::/system.slice/shop.service\n",
    );
    put(
        &root,
        "/proc/4242/status",
        "Name:\tshop\nUid:\t1001\t1001\t1001\t1001\n",
    );
    let inventory = scan(&root).await;

    let listener = of(&inventory, kinds::LISTENER)
        .into_iter()
        .find(|l| l.attrs["port"] == 3000)
        .unwrap();
    assert_eq!(
        listener.linked(rel::OWNED_BY).collect::<Vec<_>>(),
        ["unit:shop.service"]
    );
    assert_eq!(listener.attrs["process"]["user"], "shop");
    let site = of(&inventory, kinds::SITE)[0];
    assert!(
        site.linked(rel::ROUTES_TO)
            .any(|to| to == "unit:shop.service")
    );
    let shop = inventory.item("unit:shop.service").unwrap();
    assert_eq!(
        shop.linked(rel::SERVED_BY).collect::<Vec<_>>(),
        [site.key.as_str()]
    );
    assert!(
        !serde_json::to_string(&inventory)
            .unwrap()
            .contains("hunter2-sentinel")
    );
    std::fs::remove_dir_all(&root).unwrap();
}
