//! What each thing is for, and the databases among them.

use std::collections::BTreeMap;

use ever_one_discovery_api::exposure::{self, Exposure};
use ever_one_discovery_api::inventory::{Item, Role, State, class, rel};
use ever_one_discovery_api::{Refiner, kinds};
use serde_json::{Value, json};

use crate::exposure::Judge;
use crate::signatures::{Signature, lookup, tag_version};

/// Sets the role of containers, units, managed processes, stacks and ownerless listeners from
/// the signature table. An item that already has a role keeps it.
///
/// What matches nothing is somebody's application: a container (40), a unit made on this
/// machine (50) or a managed process (50). A packaged unit that matches nothing is part of the
/// system (30).
#[derive(Debug, Clone, Copy, Default)]
pub struct Roles;

fn role(signature: &Signature, version: Option<String>) -> Role {
    Role {
        class: signature.class.to_owned(),
        product: Some(signature.product.to_owned()),
        version,
        confidence: signature.confidence,
    }
}

fn fallback(class: &str, confidence: u8) -> Role {
    Role {
        class: class.to_owned(),
        product: None,
        version: None,
        confidence,
    }
}

impl Refiner for Roles {
    fn id(&self) -> &'static str {
        "roles"
    }

    fn refine(&self, items: &mut Vec<Item>) {
        for item in items.iter_mut().filter(|item| item.role.is_none()) {
            item.role = match item.kind.as_str() {
                kinds::CONTAINER => {
                    let image = item.text("image").unwrap_or("");
                    Some(lookup(image).map_or_else(
                        || fallback(class::APP, 40),
                        |signature| role(signature, tag_version(image)),
                    ))
                }
                kinds::UNIT => {
                    let program = item.text("program").unwrap_or("");
                    let local = item.text("origin") != Some("package");
                    Some(lookup(program).map_or_else(
                        || {
                            if local {
                                fallback(class::APP, 50)
                            } else {
                                fallback(class::SYSTEM, 30)
                            }
                        },
                        |signature| {
                            let mut found = role(signature, None);
                            // A unit somebody wrote on this machine is more surely theirs.
                            if local {
                                found.confidence = found.confidence.saturating_add(5).min(100);
                            }
                            found
                        },
                    ))
                }
                kinds::PROCESS => {
                    let program = item
                        .text("program")
                        .or_else(|| item.text("interpreter"))
                        .or_else(|| item.text("script"))
                        .unwrap_or("");
                    Some(
                        lookup(program).map_or_else(|| fallback(class::APP, 50), |s| role(s, None)),
                    )
                }
                kinds::STACK => Some(fallback(class::APP, 60)),
                kinds::LISTENER if item.linked(rel::OWNED_BY).next().is_none() => item
                    .attrs
                    .get("process")
                    .and_then(|process| process.get("comm"))
                    .and_then(Value::as_str)
                    .and_then(lookup)
                    .map(|signature| {
                        let mut found = role(signature, None);
                        // Known only by the name of a process nobody manages.
                        found.confidence = found.confidence.saturating_sub(15);
                        found
                    }),
                _ => None,
            };
        }
    }
}

/// Reports a `database` item for every container, unit or managed process whose role is a database
/// or a cache, so "which databases does this place run" has one answer whatever runs them. The item
/// says the engine, the version when known, the port, how far the port is reachable (`exposure`,
/// the widest verdict of its published ports and listeners: `local`, `private`, `filtered`,
/// `restricted`, `unknown` or `public`; spec 080), and links to what runs it. A database that
/// publishes no port and has no listener is `local`.
#[derive(Debug, Clone, Default)]
pub struct Databases {
    judge: Judge,
}

impl Databases {
    /// The refiner with `judge` (the host firewall's reader, once one is installed).
    #[must_use]
    pub fn new(judge: Judge) -> Self {
        Self { judge }
    }
}

impl Refiner for Databases {
    fn id(&self) -> &'static str {
        "databases"
    }

    fn refine(&self, items: &mut Vec<Item>) {
        // The ports each owner listens on, from the listeners linked to it.
        let mut listening: BTreeMap<String, Vec<(u64, Exposure)>> = BTreeMap::new();
        for item in items.iter().filter(|item| item.kind == kinds::LISTENER) {
            let Some(port) = item.attrs.get("port").and_then(Value::as_u64) else {
                continue;
            };
            for owner in item.linked(rel::OWNED_BY) {
                listening
                    .entry(owner.to_owned())
                    .or_default()
                    .push((port, self.judge.listener(item)));
            }
        }

        let mut found: Vec<Item> = Vec::new();
        for owner in items.iter() {
            let Some(owner_role) = &owner.role else {
                continue;
            };
            let runs = matches!(
                owner.kind.as_str(),
                kinds::CONTAINER | kinds::UNIT | kinds::PROCESS
            );
            let Some(product) = owner_role.product.as_deref() else {
                continue;
            };
            if !runs || !(owner_role.class == class::DATABASE || owner_role.class == class::CACHE) {
                continue;
            }
            let default_port = crate::signatures::SIGNATURES
                .iter()
                .find(|row| row.product == product)
                .and_then(|row| row.port)
                .map(u64::from);
            let mut port = default_port;
            let mut reach = Exposure::Local;
            if owner.kind == kinds::CONTAINER {
                for published in owner
                    .attrs
                    .get("ports")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                {
                    let inside = published.get("container").and_then(Value::as_u64);
                    if default_port.is_none() || inside == default_port {
                        port = published.get("host").and_then(Value::as_u64).or(port);
                        reach = reach.max(self.judge.published(published));
                    }
                }
            }
            for (listened, verdict) in listening.get(&owner.key).into_iter().flatten() {
                if default_port.is_none() || Some(*listened) == default_port || port.is_none() {
                    port = Some(*listened);
                    reach = reach.max(*verdict);
                }
            }
            let mut database = Item::new(
                kinds::DATABASE,
                &format!("{product}/{}", owner.key),
                owner.name.clone(),
            )
            .in_state(owner.state)
            .attr("engine", product)
            .attr("class", owner_role.class.clone())
            .attr("runs_as", owner.kind.clone())
            .attr(exposure::ATTR, reach.as_str())
            .link(rel::OWNED_BY, owner.key.clone());
            if let Some(version) = &owner_role.version {
                database = database.attr("version", version.clone());
            }
            if let Some(port) = port {
                database = database.attr("port", port);
            }
            let volumes: Vec<Value> = owner
                .attrs
                .get("mounts")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|mount| mount.get("source").cloned())
                .collect();
            if !volumes.is_empty() {
                database = database.attr("data", json!(volumes));
            }
            database.managed = owner.managed;
            database.role = Some(owner_role.clone());
            // Aged by the report of the probe that found what runs it (see `Item::probe`).
            database.probe.clone_from(&owner.probe);
            "databases".clone_into(&mut database.refined_by);
            found.push(database);
        }
        for database in found {
            if !items.iter().any(|item| item.key == database.key) {
                items.push(database);
            }
        }
    }
}

/// The state a group shows for its members' states.
#[must_use]
pub fn combined(states: impl IntoIterator<Item = State>) -> State {
    let mut any = false;
    let mut running = 0usize;
    let mut total = 0usize;
    for state in states {
        any = true;
        total += 1;
        match state {
            State::Failed => return State::Failed,
            State::Running => running += 1,
            State::Stopped | State::Unknown => {}
        }
    }
    if !any {
        State::Unknown
    } else if running == 0 {
        State::Stopped
    } else {
        let _ = total;
        State::Running
    }
}

#[cfg(test)]
mod tests {
    use ever_one_discovery_api::inventory::{Item, Level, State, class, rel};
    use ever_one_discovery_api::{Refiner, kinds};
    use serde_json::json;

    use super::{Databases, Roles, combined};
    use crate::notes::{Notes, PORT_PUBLIC};

    fn find<'a>(items: &'a [Item], key: &str) -> &'a Item {
        items.iter().find(|item| item.key == key).unwrap()
    }

    #[test]
    fn roles_come_from_names_and_fall_back_by_kind() {
        let mut items = vec![
            Item::new(kinds::CONTAINER, "db", "db").attr("image", "postgres:16.3-alpine"),
            Item::new(kinds::CONTAINER, "web", "web").attr("image", "ghcr.io/acme/shop:4"),
            Item::new(kinds::UNIT, "redis-server.service", "redis-server")
                .attr("program", "redis-server")
                .attr("origin", "package"),
            Item::new(kinds::UNIT, "shop.service", "shop")
                .attr("program", "shop")
                .attr("origin", "local"),
            Item::new(kinds::UNIT, "odd.service", "odd")
                .attr("program", "odd")
                .attr("origin", "package"),
            Item::new(kinds::UNIT, "api.service", "api")
                .attr("program", "node")
                .attr("origin", "local"),
            Item::new(kinds::PROCESS, "pm2/deploy/worker", "worker").attr("interpreter", "node"),
            Item::new(kinds::STACK, "shop", "shop"),
            Item::new(kinds::LISTENER, "tcp/*:11211", ":11211/tcp")
                .attr("process", json!({"comm": "memcached"})),
            Item::new(kinds::LISTENER, "tcp/*:22", ":22/tcp")
                .attr("process", json!({"comm": "sshd"}))
                .link(rel::OWNED_BY, "unit:ssh.service"),
        ];
        Roles.refine(&mut items);
        let role = |key: &str| find(&items, key).role.clone();
        let db = role("container:db").unwrap();
        assert_eq!(
            (
                db.class.as_str(),
                db.product.as_deref(),
                db.version.as_deref()
            ),
            (class::DATABASE, Some("postgres"), Some("16.3"))
        );
        let web = role("container:web").unwrap();
        assert_eq!(
            (web.class.as_str(), web.product, web.confidence),
            (class::APP, None, 40)
        );
        assert_eq!(role("unit:redis-server.service").unwrap().confidence, 95);
        assert_eq!(role("unit:shop.service").unwrap().class, class::APP);
        assert_eq!(role("unit:odd.service").unwrap().class, class::SYSTEM);
        let api = role("unit:api.service").unwrap();
        assert_eq!(
            (api.product.as_deref(), api.confidence),
            (Some("node"), 75),
            "a local unit is surer"
        );
        assert_eq!(
            role("process:pm2/deploy/worker")
                .unwrap()
                .product
                .as_deref(),
            Some("node")
        );
        assert_eq!(role("stack:shop").unwrap().class, class::APP);
        assert_eq!(role("listener:tcp/*:11211").unwrap().confidence, 80);
        assert!(
            role("listener:tcp/*:22").is_none(),
            "an owned listener is described by its owner"
        );

        // A role that is already there stays.
        let before = items.clone();
        Roles.refine(&mut items);
        assert_eq!(items, before);
    }

    #[test]
    fn a_database_item_per_engine_with_port_and_exposure() {
        let mut items = vec![
            Item::new(kinds::CONTAINER, "shop-db-1", "shop-db-1")
                .in_state(State::Running)
                .attr("image", "postgres:16")
                .attr("ports", json!([{"host_ip": "0.0.0.0", "host": 15432, "container": 5432, "proto": "tcp"}]))
                .attr("mounts", json!([{"type": "volume", "source": "shop_pgdata", "target": "/var/lib/postgresql/data"}])),
            Item::new(kinds::CONTAINER, "cache", "cache").attr("image", "valkey/valkey:8"),
            Item::new(kinds::UNIT, "mariadb.service", "mariadb")
                .in_state(State::Running)
                .attr("program", "mariadbd")
                .attr("origin", "package"),
            Item::new(kinds::LISTENER, "tcp/127.0.0.1:3306", ":3306/tcp")
                .attr("port", 3306)
                .attr("scope", "loopback")
                .link(rel::OWNED_BY, "unit:mariadb.service"),
            Item::new(kinds::CONTAINER, "web", "web").attr("image", "nginx:1.27"),
        ];
        "engine".clone_into(&mut items[0].probe);
        "units".clone_into(&mut items[2].probe);
        Roles.refine(&mut items);
        Databases::default().refine(&mut items);
        let pg = find(&items, "database:postgres/container:shop-db-1");
        assert_eq!(pg.state, State::Running);
        assert_eq!(pg.attrs["engine"], "postgres");
        assert_eq!(pg.attrs["version"], "16");
        assert_eq!(pg.attrs["port"], 15432);
        assert_eq!(pg.attrs["exposure"], "unknown", "0.0.0.0, not checked");
        assert_eq!(pg.attrs["data"], json!(["shop_pgdata"]));
        assert_eq!(
            pg.linked(rel::OWNED_BY).collect::<Vec<_>>(),
            ["container:shop-db-1"]
        );
        // Aged by the report of the probe that found what runs it; the refiner is named apart.
        assert_eq!(
            (pg.probe.as_str(), pg.refined_by.as_str()),
            ("engine", "databases")
        );
        let cache = find(&items, "database:valkey/container:cache");
        assert_eq!(
            (
                cache.attrs["port"].as_u64(),
                cache.attrs["exposure"].as_str()
            ),
            (Some(6379), Some("local"))
        );
        let maria = find(&items, "database:mariadb/unit:mariadb.service");
        assert_eq!(
            (
                maria.attrs["port"].as_u64(),
                maria.attrs["exposure"].as_str()
            ),
            (Some(3306), Some("local"))
        );
        assert_eq!(maria.probe, "units");
        // Control: a web server is not a database; and a second run adds nothing.
        assert_eq!(
            items
                .iter()
                .filter(|item| item.kind == kinds::DATABASE)
                .count(),
            3
        );
        let before = items.len();
        Databases::default().refine(&mut items);
        assert_eq!(items.len(), before);
    }

    /// A database's verdict is the widest of its published ports and its listeners, in whatever
    /// order they come; a port published on one public address is not checked (`unknown`) and keeps
    /// its critical `port.public`.
    #[test]
    fn a_databases_verdict_is_the_widest_of_its_ports() {
        let published = |name: &str, ports: serde_json::Value| {
            Item::new(kinds::CONTAINER, name, name)
                .in_state(State::Running)
                .attr("image", "postgres:16")
                .attr("ports", ports)
        };
        let port = |ip: &str, host: u16| json!({"host_ip": ip, "host": host, "container": 5432, "proto": "tcp"});
        let listener = |owner: &str, scope: &str, address: &str| {
            Item::new(
                kinds::LISTENER,
                &format!("tcp/{address}:5432/{owner}"),
                ":5432/tcp",
            )
            .attr("proto", "tcp")
            .attr("address", address)
            .attr("port", 5432)
            .attr("scope", scope)
            .link(rel::OWNED_BY, format!("container:{owner}"))
        };
        let mut items = vec![
            // Two published ports, the wider first.
            published(
                "both",
                json!([port("0.0.0.0", 5432), port("127.0.0.1", 15432)]),
            ),
            // A published port beyond the machine, then a loopback listener.
            published("then-loopback", json!([port("", 5432)])),
            listener("then-loopback", "loopback", "127.0.0.1"),
            // A loopback published port, then a wildcard listener.
            published("then-wildcard", json!([port("127.0.0.1", 5432)])),
            listener("then-wildcard", "any", "*"),
            // One public address.
            published("on-public", json!([port("203.0.113.9", 5432)])),
            // The control: loopback only, both ways.
            published("loopback", json!([port("127.0.0.1", 5432)])),
            listener("loopback", "loopback", "127.0.0.1"),
        ];
        Roles.refine(&mut items);
        Databases::default().refine(&mut items);
        Notes::new().refine(&mut items);
        let verdict = |name: &str| {
            let db = find(&items, &format!("database:postgres/container:{name}"));
            let public = db.notes.iter().find(|n| n.code == PORT_PUBLIC).map(|n| {
                (
                    n.level,
                    n.data["exposure"].as_str().unwrap_or("").to_owned(),
                )
            });
            (
                db.attrs["exposure"].as_str().unwrap_or("").to_owned(),
                public,
            )
        };
        let critical = |e: &str| Some((Level::Critical, e.to_owned()));
        for (name, want) in [
            ("both", ("unknown".to_owned(), critical("unknown"))),
            ("then-loopback", ("unknown".to_owned(), critical("unknown"))),
            ("then-wildcard", ("unknown".to_owned(), critical("unknown"))),
            ("on-public", ("unknown".to_owned(), critical("unknown"))),
            ("loopback", ("local".to_owned(), None)),
        ] {
            assert_eq!(verdict(name), want, "{name}");
        }
    }

    #[test]
    fn combined_states() {
        assert_eq!(combined([]), State::Unknown);
        assert_eq!(combined([State::Running, State::Running]), State::Running);
        assert_eq!(combined([State::Stopped, State::Unknown]), State::Stopped);
        assert_eq!(combined([State::Running, State::Failed]), State::Failed);
        assert_eq!(combined([State::Running, State::Stopped]), State::Running);
    }
}
