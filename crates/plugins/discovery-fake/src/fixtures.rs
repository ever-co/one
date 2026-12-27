//! Named fixture inventories, built in Rust: what a scan of a small server reports, and the
//! variants a test walks through to see items found, changed, gone and back.
//!
//! `small-server` is one Compose stack `shop` (an app, a Postgres database and a Redis cache),
//! two services (`nginx.service`, the proxy, and `backup.service`, which failed), a site
//! `shop.example.com` with its certificate, the listeners that hold the ports, a crontab line,
//! a named volume and the stack's network. Links are consistent: every container is part of the
//! stack, every listener is owned by what holds it, the site routes to the app's listener and is
//! secured by its certificate, the database item is owned by its container. Nothing in it is a
//! secret: variables are names, as a real probe reports them.

use ever_one_discovery_api::inventory::{Item, Level, Note, ProbeReport, ProbeStatus, Role, rel};
use ever_one_discovery_api::{Inventory, State};
use serde_json::json;

/// The names [`named`] knows: the small server; `-changed` (a newer app image, and a worker
/// container joined); `-cache-gone` (as changed, without the cache container and its port);
/// `-engine-skipped` (as cache-gone, with the container engine's probe skipped, so no container,
/// stack, volume or network is reported); `empty`.
pub const NAMES: &[&str] = &[
    "small-server",
    "small-server-changed",
    "small-server-cache-gone",
    "small-server-engine-skipped",
    "empty",
];

/// The fixture `name`, assembled (one item per key, fingerprints set, sorted).
#[must_use]
pub fn named(name: &str) -> Option<Inventory> {
    let opts = match name {
        "small-server" => Server::default(),
        "small-server-changed" => Server::changed(),
        "small-server-cache-gone" => Server {
            cache: false,
            ..Server::changed()
        },
        "small-server-engine-skipped" => Server {
            engine: ProbeStatus::Skipped,
            cache: false,
            ..Server::changed()
        },
        "empty" => return Some(Inventory::assemble(0, 0, Vec::new(), Vec::new())),
        _ => return None,
    };
    Some(opts.inventory())
}

/// The small server, with the knobs the variants turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Server {
    /// The app's image tag.
    pub app_version: String,
    /// A second app container, `shop-worker-1`, runs.
    pub worker: bool,
    /// The cache container (and the port it holds) is there.
    pub cache: bool,
    /// How the container engine's probe ended: anything but `ok` means no container, stack,
    /// volume or network is reported.
    pub engine: ProbeStatus,
}

impl Default for Server {
    fn default() -> Self {
        Self {
            app_version: "1.4.2".into(),
            worker: false,
            cache: true,
            engine: ProbeStatus::Ok,
        }
    }
}

fn role(class: &str, product: &str, version: Option<&str>) -> Role {
    Role {
        class: class.into(),
        product: Some(product.into()),
        version: version.map(str::to_owned),
        confidence: 90,
    }
}

fn probed(mut item: Item, probe: &str) -> Item {
    probe.clone_into(&mut item.probe);
    item
}

fn report(id: &str, status: ProbeStatus, items: usize) -> ProbeReport {
    ProbeReport {
        id: id.into(),
        version: 1,
        status,
        items: u32::try_from(items).unwrap_or(u32::MAX),
        took_ms: 4,
        note: (status == ProbeStatus::Skipped).then(|| "no container engine here".to_owned()),
    }
}

impl Server {
    /// `small-server-changed`: the app runs a newer image, and a worker container joined.
    #[must_use]
    pub fn changed() -> Self {
        Self {
            app_version: "1.4.3".into(),
            worker: true,
            ..Self::default()
        }
    }

    fn containers(&self) -> Vec<Item> {
        let container = |name: &str, image: &str, service: &str| {
            probed(
                Item::new("container", name, name)
                    .in_state(State::Running)
                    .attr("image", image)
                    .attr("restart", "unless-stopped")
                    .attr("compose_service", service)
                    .link(rel::PART_OF, "stack:shop")
                    .link(rel::JOINS, "network:shop_default"),
                "engine",
            )
        };
        let mut app = container(
            "shop-app-1",
            &format!("ghcr.io/example/shop:{}", self.app_version),
            "app",
        )
        .attr(
            "ports",
            json!([{ "host": "127.0.0.1:8080", "container": 8080 }]),
        )
        .attr(
            "env",
            json!([{ "name": "DATABASE_URL", "secret": true },
                            { "name": "PORT", "secret": false }]),
        );
        app.role = Some(role("app", "shop", Some(&self.app_version)));
        let mut db = container("shop-db-1", "postgres:16", "db")
            .attr(
                "env",
                json!([{ "name": "POSTGRES_PASSWORD", "secret": true }]),
            )
            .link(rel::MOUNTS, "volume:shop_pgdata");
        db.role = Some(role("database", "postgres", Some("16")));
        let mut out = vec![app, db];
        if self.cache {
            let mut cache = container("shop-cache-1", "redis:7", "cache");
            cache.role = Some(role("cache", "redis", Some("7")));
            out.push(cache);
        }
        if self.worker {
            let mut worker = container(
                "shop-worker-1",
                &format!("ghcr.io/example/shop:{}", self.app_version),
                "worker",
            );
            worker.role = Some(role("app", "shop", Some(&self.app_version)));
            out.push(worker);
        }
        let mut services: Vec<&str> = vec!["app", "db"];
        if self.cache {
            services.push("cache");
        }
        if self.worker {
            services.push("worker");
        }
        services.sort_unstable();
        // As a real scan reports it: made by the `stacks` refiner, aged with the `engine` probe
        // its containers came from.
        let mut stack = probed(
            Item::new("stack", "shop", "shop")
                .in_state(State::Running)
                .attr("services", json!(services))
                .attr("working_dir", "/srv/shop"),
            "engine",
        );
        "stacks".clone_into(&mut stack.refined_by);
        out.push(stack);
        out.push(probed(
            Item::new("volume", "shop_pgdata", "shop_pgdata")
                .attr("driver", "local")
                .attr("mountpoint", "/var/lib/docker/volumes/shop_pgdata/_data"),
            "engine",
        ));
        out.push(probed(
            Item::new("network", "shop_default", "shop_default")
                .attr("driver", "bridge")
                .attr("subnet", "172.18.0.0/16"),
            "engine",
        ));
        out
    }

    fn host(&self) -> Vec<Item> {
        let mut nginx = probed(
            Item::new("unit", "nginx.service", "nginx")
                .in_state(State::Running)
                .attr("exec", "/usr/sbin/nginx -g 'daemon on; master_process on;'")
                .attr("user", "root")
                .attr("origin", "package"),
            "units",
        );
        nginx.role = Some(role("proxy", "nginx", None));
        let mut backup = probed(
            Item::new("unit", "backup.service", "backup")
                .in_state(State::Failed)
                .attr("exec", "/usr/local/bin/backup.sh")
                .attr("user", "backup")
                .attr("origin", "local"),
            "units",
        );
        backup.note(Note::new("restart.none", Level::Warning));
        let listener = |proto: &str, address: &str, port: u16, owner: &str| {
            probed(
                Item::new(
                    "listener",
                    &format!("{proto}/{address}:{port}"),
                    format!("{address}:{port}"),
                )
                .attr("protocol", proto)
                .attr("address", address)
                .attr("port", port)
                // A wildcard bind with no firewall read is not checked (spec 080).
                .attr(
                    "exposure",
                    if address == "127.0.0.1" {
                        "local"
                    } else {
                        "unknown"
                    },
                )
                .link(rel::OWNED_BY, owner),
                "listeners",
            )
        };
        let mut out = vec![
            nginx,
            backup,
            listener("tcp", "*", 443, "unit:nginx.service"),
            listener("tcp", "*", 80, "unit:nginx.service"),
            listener("tcp", "127.0.0.1", 8080, "container:shop-app-1"),
            listener("tcp", "127.0.0.1", 5432, "container:shop-db-1"),
        ];
        if self.cache {
            out.push(listener("tcp", "127.0.0.1", 6379, "container:shop-cache-1"));
        }
        out.push(probed(
            Item::new("schedule", "cron/root/0", "nightly dump")
                .attr("when", "0 3 * * *")
                .attr("command", "/usr/local/bin/dump.sh")
                .attr("user", "root")
                .attr("manager", "cron"),
            "schedules",
        ));
        out.push(probed(
            Item::new("site", "nginx/shop.example.com/443", "shop.example.com")
                .in_state(State::Running)
                .attr("names", json!(["shop.example.com"]))
                .attr("proxy", "nginx")
                .attr("upstream", "http://127.0.0.1:8080")
                .link(rel::ROUTES_TO, "listener:tcp/127.0.0.1:8080")
                .link(rel::ROUTES_TO, "container:shop-app-1")
                .link(
                    rel::SECURED_BY,
                    "certificate:/etc/letsencrypt/live/shop.example.com/fullchain.pem",
                ),
            "sites.nginx",
        ));
        out.push(probed(
            Item::new(
                "certificate",
                "/etc/letsencrypt/live/shop.example.com/fullchain.pem",
                "shop.example.com",
            )
            .attr("names", json!(["shop.example.com"]))
            .attr("issuer", "R11")
            .attr("not_after", "2027-02-01T00:00:00Z")
            .attr("renewal", "certbot"),
            "certificates",
        ));
        out
    }

    /// The inventory this server's scan reports.
    #[must_use]
    pub fn inventory(&self) -> Inventory {
        let engine_ran = self.engine == ProbeStatus::Ok;
        let containers = if engine_ran {
            self.containers()
        } else {
            Vec::new()
        };
        let mut items = containers.clone();
        let mut host = self.host();
        let count = |probe: &str, all: &[Item]| all.iter().filter(|i| i.probe == probe).count();
        let reports = vec![
            report("engine", self.engine, containers.len()),
            report("units", ProbeStatus::Ok, count("units", &host)),
            report("listeners", ProbeStatus::Ok, count("listeners", &host)),
            report("schedules", ProbeStatus::Ok, count("schedules", &host)),
            report("sites.nginx", ProbeStatus::Ok, count("sites.nginx", &host)),
            report(
                "certificates",
                ProbeStatus::Ok,
                count("certificates", &host),
            ),
        ];
        items.append(&mut host);
        if engine_ran {
            // The `databases` refiner's item, as a real scan reports it: keyed by engine and
            // owner, aged with the probe that found its container.
            let mut db = Item::new("database", "postgres/container:shop-db-1", "shop-db-1")
                .in_state(State::Running)
                .attr("engine", "postgres")
                .attr("version", "16")
                .link(rel::OWNED_BY, "container:shop-db-1");
            db.role = Some(role("database", "postgres", Some("16")));
            db.note(Note::new("backup.unknown", Level::Info));
            "engine".clone_into(&mut db.probe);
            "databases".clone_into(&mut db.refined_by);
            items.push(db);
        }
        Inventory::assemble(1_763_000_000_000, 120, reports, items)
    }
}

#[cfg(test)]
mod tests {
    use ever_one_discovery_api::inventory::rel;
    use ever_one_discovery_api::{ItemKinds, ProbeStatus};

    use super::{NAMES, named};

    #[test]
    fn every_fixture_is_valid_and_its_links_point_inside_it() {
        let kinds = ItemKinds::new();
        for name in NAMES {
            let inventory = named(name).unwrap();
            let checked = inventory.clone().validate().unwrap();
            assert_eq!(checked, inventory, "{name}: assembled is already valid");
            for item in &inventory.items {
                assert!(kinds.get(&item.kind).is_some(), "{name}: {}", item.key);
                for link in &item.links {
                    assert!(
                        inventory.item(&link.to).is_some(),
                        "{name}: {} → {}",
                        item.key,
                        link.to
                    );
                }
            }
        }
        assert!(named("nope").is_none());
    }

    #[test]
    fn the_small_server_has_what_the_spec_scenario_describes() {
        let inventory = named("small-server").unwrap();
        let of = |kind: &str| inventory.of_kind(kind).count();
        assert_eq!(of("container"), 3);
        assert_eq!(of("stack"), 1);
        assert_eq!(of("unit"), 2);
        assert_eq!(of("site"), 1);
        assert_eq!(of("certificate"), 1);
        assert_eq!(of("schedule"), 1);
        assert!(of("listener") >= 4);
        let site = inventory.item("site:nginx/shop.example.com/443").unwrap();
        assert!(site.linked(rel::SECURED_BY).next().is_some());
        assert!(
            site.linked(rel::ROUTES_TO)
                .any(|to| to == "container:shop-app-1")
        );
        // Names, never values: the variables are names only.
        let text = serde_json::to_string(&inventory).unwrap();
        assert!(
            text.contains("POSTGRES_PASSWORD"),
            "control: the name is there"
        );
        assert!(
            !text.contains("POSTGRES_PASSWORD="),
            "no value follows a name"
        );
    }

    #[test]
    fn the_variants_move_exactly_what_their_names_say() {
        let base = named("small-server").unwrap();
        let changed = named("small-server-changed").unwrap();
        let app = |i: &ever_one_discovery_api::Inventory| {
            i.item("container:shop-app-1").unwrap().fingerprint.clone()
        };
        assert_ne!(app(&base), app(&changed));
        assert!(changed.item("container:shop-worker-1").is_some());
        assert_eq!(
            base.item("unit:nginx.service").unwrap().fingerprint,
            changed.item("unit:nginx.service").unwrap().fingerprint,
            "control: what did not change keeps its fingerprint"
        );
        let gone = named("small-server-cache-gone").unwrap();
        assert!(gone.item("container:shop-cache-1").is_none());
        assert!(gone.item("listener:tcp/127.0.0.1:6379").is_none());
        let skipped = named("small-server-engine-skipped").unwrap();
        assert_eq!(skipped.of_kind("container").count(), 0);
        assert_eq!(
            skipped
                .probes
                .iter()
                .find(|r| r.id == "engine")
                .unwrap()
                .status,
            ProbeStatus::Skipped
        );
    }
}
