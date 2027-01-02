//! Who holds which port, and which site reaches which service.
//!
//! Probes report things one family at a time: the engine knows containers and the ports they
//! publish, the host probe knows listening sockets and the control group of the process behind
//! each, the web probes know which address a site forwards to. These two refiners join them.

use std::collections::BTreeMap;

use ever_one_discovery_api::inventory::{Item, State, rel};
use ever_one_discovery_api::{Refiner, kinds};
use serde_json::Value;

/// Links each listening socket to the container that holds it: through the control group of
/// its process (the container's id), or through the port the container publishes on the host.
#[derive(Debug, Clone, Copy, Default)]
pub struct Owners;

impl Refiner for Owners {
    fn id(&self) -> &'static str {
        "owners"
    }

    fn refine(&self, items: &mut Vec<Item>) {
        let mut by_id: BTreeMap<String, String> = BTreeMap::new();
        let mut by_port: BTreeMap<(u64, String), String> = BTreeMap::new();
        for item in items.iter().filter(|item| item.kind == kinds::CONTAINER) {
            if let Some(id) = item.text("id") {
                by_id.insert(id.to_owned(), item.key.clone());
            }
            for port in item
                .attrs
                .get("ports")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                if let Some(host) = port.get("host").and_then(Value::as_u64) {
                    let proto = port.get("proto").and_then(Value::as_str).unwrap_or("tcp");
                    by_port
                        .entry((host, proto.to_owned()))
                        .or_insert_with(|| item.key.clone());
                }
            }
        }
        // The last resort, for a host whose process table the scan could not read: a running unit
        // whose program listens on this port by default, when exactly one such unit runs.
        let mut by_default: BTreeMap<u64, Vec<String>> = BTreeMap::new();
        for item in items
            .iter()
            .filter(|item| item.kind == kinds::UNIT && item.state == State::Running)
        {
            let port = item
                .text("program")
                .and_then(crate::signatures::lookup)
                .and_then(|signature| signature.port);
            if let Some(port) = port {
                by_default
                    .entry(u64::from(port))
                    .or_default()
                    .push(item.key.clone());
            }
        }
        for item in items.iter_mut().filter(|item| item.kind == kinds::LISTENER) {
            if item.linked(rel::OWNED_BY).next().is_some() {
                continue;
            }
            let port = item.attrs.get("port").and_then(Value::as_u64);
            let proto = item.text("proto").unwrap_or("tcp").to_owned();
            let seen = item
                .text("cgroup_container")
                .and_then(|id| by_id.get(id))
                .or_else(|| by_port.get(&(port?, proto.clone())))
                .cloned();
            if let Some(owner) = seen {
                item.add_link(rel::OWNED_BY, owner);
                continue;
            }
            let guessed = port
                .filter(|_| proto == "tcp" && !item.attrs.contains_key("process"))
                .and_then(|port| by_default.get(&port))
                .filter(|units| units.len() == 1)
                .and_then(|units| units.first())
                .cloned();
            if let Some(owner) = guessed {
                item.add_link(rel::OWNED_BY, owner);
                // Said, so a surface can show it as an inference and not as a fact.
                item.attrs
                    .insert("owner_guessed".to_owned(), Value::Bool(true));
            }
        }
    }
}

/// Links each site to what its upstreams reach: the listener on that port, the unit or container
/// that owns the listener, or the container a name on the engine's network resolves to. The
/// reached thing is linked back (`served_by`). A site without a state takes its proxy's.
#[derive(Debug, Clone, Copy, Default)]
pub struct Routes;

/// One upstream address as a site states it.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Upstream {
    /// A port on this machine.
    Local(u64),
    /// A named host and a port (a container or a service name on the engine's network).
    Named(String, u64),
    /// Something this refiner cannot follow (a socket path, a variable, another machine).
    Other,
}

fn parse_upstream(text: &str) -> Upstream {
    let text = text.trim();
    let text = text.split_once("://").map_or(text, |(_, rest)| rest);
    let text = text.split(['/', '?']).next().unwrap_or(text);
    if text.is_empty() || text.starts_with("unix:") || text.contains(['$', '{']) {
        return Upstream::Other;
    }
    let (host, port) = if let Some(rest) = text.strip_prefix('[') {
        match rest.split_once("]:") {
            Some((host, port)) => (host, port),
            None => return Upstream::Other,
        }
    } else {
        match text.rsplit_once(':') {
            Some((host, port)) => (host, port),
            None => return Upstream::Other,
        }
    };
    let Ok(port) = port.parse::<u64>() else {
        return Upstream::Other;
    };
    let local = host.is_empty()
        || host == "localhost"
        || host == "::1"
        || host == "0.0.0.0"
        || host == "*"
        || host.starts_with("127.");
    if local {
        Upstream::Local(port)
    } else if host.parse::<std::net::IpAddr>().is_ok() {
        Upstream::Other
    } else {
        Upstream::Named(host.to_ascii_lowercase(), port)
    }
}

impl Refiner for Routes {
    fn id(&self) -> &'static str {
        "routes"
    }

    fn refine(&self, items: &mut Vec<Item>) {
        // What a local port leads to: the listener, then its owner.
        let mut local: BTreeMap<u64, (String, Option<String>)> = BTreeMap::new();
        let mut named: BTreeMap<String, String> = BTreeMap::new();
        let mut proxies: BTreeMap<&'static str, State> = BTreeMap::new();
        for item in items.iter() {
            match item.kind.as_str() {
                kinds::LISTENER if item.text("proto").unwrap_or("tcp") == "tcp" => {
                    if let Some(port) = item.attrs.get("port").and_then(Value::as_u64) {
                        let owner = item.linked(rel::OWNED_BY).next().map(str::to_owned);
                        local
                            .entry(port)
                            .or_insert_with(|| (item.key.clone(), owner));
                    }
                }
                kinds::CONTAINER => {
                    named.insert(item.name.to_ascii_lowercase(), item.key.clone());
                    if let Some(service) = item
                        .attrs
                        .get("compose")
                        .and_then(|compose| compose.get("service"))
                        .and_then(Value::as_str)
                    {
                        named
                            .entry(service.to_ascii_lowercase())
                            .or_insert_with(|| item.key.clone());
                    }
                    note_proxy(&mut proxies, item.text("image").unwrap_or(""), item.state);
                }
                kinds::UNIT => {
                    note_proxy(&mut proxies, item.text("program").unwrap_or(""), item.state);
                }
                _ => {}
            }
        }

        // Collect first, then apply: a site and what it reaches are items of the same list.
        let mut links: Vec<(String, &'static str, String)> = Vec::new();
        for site in items.iter_mut().filter(|item| item.kind == kinds::SITE) {
            if site.state == State::Unknown
                && let Some(state) = site.text("proxy").and_then(|proxy| proxies.get(proxy))
            {
                site.state = *state;
            }
            let upstreams: Vec<String> = site
                .attrs
                .get("upstreams")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|value| value.as_str().map(str::to_owned))
                .collect();
            for upstream in upstreams {
                match parse_upstream(&upstream) {
                    Upstream::Local(port) => {
                        if let Some((listener, owner)) = local.get(&port) {
                            links.push((site.key.clone(), rel::ROUTES_TO, listener.clone()));
                            if let Some(owner) = owner {
                                links.push((site.key.clone(), rel::ROUTES_TO, owner.clone()));
                                links.push((owner.clone(), rel::SERVED_BY, site.key.clone()));
                            }
                        }
                    }
                    Upstream::Named(host, _) => {
                        if let Some(container) = named.get(&host) {
                            links.push((site.key.clone(), rel::ROUTES_TO, container.clone()));
                            links.push((container.clone(), rel::SERVED_BY, site.key.clone()));
                        }
                    }
                    Upstream::Other => {}
                }
            }
        }
        let index: BTreeMap<String, usize> = items
            .iter()
            .enumerate()
            .map(|(at, item)| (item.key.clone(), at))
            .collect();
        for (from, relation, to) in links {
            if let Some(item) = index.get(&from).and_then(|at| items.get_mut(*at)) {
                item.add_link(relation, to);
            }
        }
    }
}

/// Remembers the state of a proxy this host runs, by the name sites use for it.
fn note_proxy(proxies: &mut BTreeMap<&'static str, State>, name: &str, state: State) {
    let proxy = match crate::signatures::normalise(name).as_str() {
        "nginx" | "openresty" => "nginx",
        "caddy" => "caddy",
        "apache2" | "httpd" | "apache" => "apache",
        _ => return,
    };
    // A running instance wins over a stopped one of the same proxy.
    let entry = proxies.entry(proxy).or_insert(state);
    if state == State::Running {
        *entry = State::Running;
    }
}

#[cfg(test)]
mod tests {
    use ever_one_discovery_api::inventory::{Item, State, rel};
    use ever_one_discovery_api::{Refiner, kinds};
    use serde_json::json;

    use super::{Owners, Routes, Upstream, parse_upstream};

    fn linked(item: &Item, relation: &str) -> Vec<String> {
        item.linked(relation).map(str::to_owned).collect()
    }

    fn find<'a>(items: &'a [Item], key: &str) -> &'a Item {
        items.iter().find(|item| item.key == key).unwrap()
    }

    #[test]
    fn upstream_addresses() {
        assert_eq!(parse_upstream("127.0.0.1:3000"), Upstream::Local(3000));
        assert_eq!(
            parse_upstream("http://localhost:8080/api"),
            Upstream::Local(8080)
        );
        assert_eq!(parse_upstream("[::1]:9000"), Upstream::Local(9000));
        assert_eq!(parse_upstream(":8000"), Upstream::Local(8000));
        assert_eq!(
            parse_upstream("App:3000"),
            Upstream::Named("app".into(), 3000)
        );
        assert_eq!(parse_upstream("10.0.0.7:5432"), Upstream::Other);
        assert_eq!(
            parse_upstream("unix:/run/php/php8.3-fpm.sock"),
            Upstream::Other
        );
        assert_eq!(parse_upstream("$backend"), Upstream::Other);
        assert_eq!(parse_upstream("{$UPSTREAM}:80"), Upstream::Other);
        assert_eq!(parse_upstream("nothing"), Upstream::Other);
    }

    #[test]
    fn a_listener_finds_its_container_by_control_group_or_published_port() {
        let id = "a".repeat(64);
        let mut items = vec![
            Item::new(kinds::CONTAINER, "web", "web")
                .attr("id", id.clone())
                .attr(
                    "ports",
                    json!([{"host": 8080, "container": 80, "proto": "tcp"}]),
                ),
            Item::new(kinds::LISTENER, "tcp/127.0.0.1:9000", ":9000/tcp")
                .attr("port", 9000)
                .attr("proto", "tcp")
                .attr("cgroup_container", id),
            Item::new(kinds::LISTENER, "tcp/*:8080", ":8080/tcp")
                .attr("port", 8080)
                .attr("proto", "tcp"),
            Item::new(kinds::LISTENER, "udp/*:8080", ":8080/udp")
                .attr("port", 8080)
                .attr("proto", "udp"),
            Item::new(kinds::LISTENER, "tcp/*:22", ":22/tcp")
                .attr("port", 22)
                .attr("proto", "tcp")
                .link(rel::OWNED_BY, "unit:ssh.service"),
        ];
        Owners.refine(&mut items);
        assert_eq!(
            linked(find(&items, "listener:tcp/127.0.0.1:9000"), rel::OWNED_BY),
            ["container:web"]
        );
        assert_eq!(
            linked(find(&items, "listener:tcp/*:8080"), rel::OWNED_BY),
            ["container:web"]
        );
        // Controls: another protocol on the same port, and a listener that already has an owner.
        assert_eq!(
            linked(find(&items, "listener:udp/*:8080"), rel::OWNED_BY),
            Vec::<String>::new()
        );
        assert_eq!(
            linked(find(&items, "listener:tcp/*:22"), rel::OWNED_BY),
            ["unit:ssh.service"]
        );
    }

    #[test]
    fn an_unseen_owner_is_guessed_from_the_default_port_only_when_one_unit_fits() {
        let unit = |name: &str, program: &str| {
            Item::new(kinds::UNIT, name, name)
                .in_state(State::Running)
                .attr("program", program)
        };
        let listener = |port: u64| {
            Item::new(kinds::LISTENER, &format!("tcp/*:{port}"), "l")
                .attr("port", port)
                .attr("proto", "tcp")
        };
        let mut items = vec![
            unit("postgresql.service", "postgres"),
            unit("redis-a.service", "redis-server"),
            unit("redis-b.service", "redis-server"),
            unit("mariadb.service", "mariadbd").in_state(State::Stopped),
            listener(5432),
            listener(6379),
            listener(3306),
            // Its process was seen and belongs to nobody known: no guess.
            listener(11211).attr("process", json!({"comm": "memcached"})),
        ];
        Owners.refine(&mut items);
        let guessed = find(&items, "listener:tcp/*:5432");
        assert_eq!(linked(guessed, rel::OWNED_BY), ["unit:postgresql.service"]);
        assert_eq!(guessed.attrs["owner_guessed"], true);
        // Controls: two candidates, a stopped candidate, a visible process.
        for port in [6379, 3306, 11211] {
            let other = find(&items, &format!("listener:tcp/*:{port}"));
            assert!(linked(other, rel::OWNED_BY).is_empty(), "{port}");
            assert!(!other.attrs.contains_key("owner_guessed"));
        }
    }

    #[test]
    fn a_site_reaches_the_listener_its_owner_and_named_containers() {
        let mut items = vec![
            Item::new(kinds::UNIT, "nginx.service", "nginx")
                .in_state(State::Running)
                .attr("program", "nginx"),
            Item::new(kinds::UNIT, "shop.service", "shop").in_state(State::Running),
            Item::new(kinds::LISTENER, "tcp/127.0.0.1:3000", ":3000/tcp")
                .attr("port", 3000)
                .attr("proto", "tcp")
                .link(rel::OWNED_BY, "unit:shop.service"),
            Item::new(kinds::CONTAINER, "blog-app-1", "blog-app-1")
                .attr("compose", json!({"project": "blog", "service": "app"})),
            Item::new(kinds::SITE, "nginx/shop.example/443", "shop.example")
                .attr("proxy", "nginx")
                .attr(
                    "upstreams",
                    json!(["127.0.0.1:3000", "app:8080", "10.1.1.1:80"]),
                ),
        ];
        Routes.refine(&mut items);
        let site = find(&items, "site:nginx/shop.example/443");
        assert_eq!(
            site.state,
            State::Running,
            "the site takes its proxy's state"
        );
        assert_eq!(
            linked(site, rel::ROUTES_TO),
            [
                "listener:tcp/127.0.0.1:3000",
                "unit:shop.service",
                "container:blog-app-1"
            ]
        );
        assert_eq!(
            linked(find(&items, "unit:shop.service"), rel::SERVED_BY),
            ["site:nginx/shop.example/443"]
        );
        assert_eq!(
            linked(find(&items, "container:blog-app-1"), rel::SERVED_BY),
            ["site:nginx/shop.example/443"]
        );
        // Running the refiner again adds nothing.
        let before = items.clone();
        Routes.refine(&mut items);
        assert_eq!(items, before);
    }
}
