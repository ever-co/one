//! The `routes.labels` refiner: routes declared in containers' labels, as `site` items.
//!
//! Two label grammars are read:
//!
//! - **router** labels, as Traefik reads them: `traefik.http.routers.<r>.rule` with `Host(…)`,
//!   `HostHeader(…)`, `Path(…)` and `PathPrefix(…)` matchers joined by `||` / `&&` (the boolean
//!   structure is flattened; a negated matcher is ignored), `.tls` / `.tls.*` for TLS,
//!   `.entrypoints`, and the port of `traefik.http.services.<s>.loadbalancer.server.port`;
//! - **caddy** labels, as the Caddy label proxy reads them: `caddy` / `caddy_<n>` hold site
//!   addresses, `<that label>.reverse_proxy` holds `{{upstreams <port>}}` or `host:port`.

use std::collections::{BTreeMap, BTreeSet};

use ever_one_discovery_api::inventory::{MAX_NAME, rel};
use ever_one_discovery_api::{Item, Refiner, kinds, redact};
use serde_json::{Map, Value};

use crate::{cut, put, upsert};

/// The refiner's id.
const ID: &str = "routes.labels";

/// The most routes one container declares that are reported.
const MAX_ROUTES: usize = 32;

/// The most names, paths or upstreams one site carries.
const MAX_NAMES: usize = 50;

/// Turns the routes declared in containers' `labels` into `site` items (see the module
/// documentation for the grammars). A site is in its container's state, links `routes_to` → the
/// container, and the container links `served_by` → the site. A container labelled
/// `traefik.enable=false` declares no router. Running the refiner twice changes nothing.
#[derive(Debug, Clone, Copy, Default)]
pub struct LabelRoutes;

impl Refiner for LabelRoutes {
    fn id(&self) -> &'static str {
        ID
    }

    fn refine(&self, items: &mut Vec<Item>) {
        let mut found: Vec<(usize, Item)> = Vec::new();
        for (at, container) in items.iter().enumerate() {
            if container.kind != kinds::CONTAINER {
                continue;
            }
            let Some(labels) = container.attrs.get("labels").and_then(Value::as_object) else {
                continue;
            };
            let mut routes = routers(container, labels);
            routes.extend(caddy(container, labels));
            found.extend(
                routes
                    .into_iter()
                    .take(MAX_ROUTES)
                    .map(|route| (at, site(container, route))),
            );
        }
        for (at, site) in found {
            if let Some(container) = items.get_mut(at) {
                container.add_link(rel::SERVED_BY, site.key.clone());
            }
            upsert(items, site);
        }
    }
}

/// One route as a grammar declares it.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
struct Route {
    /// The router's name, or the caddy label (`caddy`, `caddy_1`).
    label: String,
    /// `router` or `caddy`.
    grammar: &'static str,
    /// The host names, in the order they are written.
    hosts: Vec<String>,
    /// The paths it matches.
    paths: Vec<String>,
    /// Whether it is served over TLS.
    tls: bool,
    /// Where it sends traffic (`<container>:<port>`).
    upstreams: Vec<String>,
    /// The proxy's entry points it listens on.
    entrypoints: Vec<String>,
}

/// The `site` item of `route`, declared on `container`.
fn site(container: &Item, route: Route) -> Item {
    let native = format!("labels/{}/{}", container.name, route.label);
    let shown = route.hosts.first().unwrap_or(&route.label);
    let mut item = Item::new(kinds::SITE, &native, cut(shown, MAX_NAME))
        .in_state(container.state)
        .link(rel::ROUTES_TO, container.key.clone());
    // Aged by the report of the probe that found the container (see `Item::probe`).
    item.probe = if container.probe.is_empty() {
        crate::containers::ID.to_owned()
    } else {
        container.probe.clone()
    };
    ID.clone_into(&mut item.refined_by);
    item.managed = container.managed;
    let sorted = |list: Vec<String>| -> Value {
        let set: BTreeSet<String> = list.into_iter().collect();
        set.into_iter().take(MAX_NAMES).map(Value::from).collect()
    };
    let attrs = &mut item.attrs;
    attrs.insert("proxy".to_owned(), "labels".into());
    attrs.insert("grammar".to_owned(), route.grammar.into());
    put(attrs, "names", sorted(route.hosts));
    put(attrs, "paths", sorted(route.paths));
    attrs.insert("tls".to_owned(), route.tls.into());
    put(attrs, "upstreams", sorted(route.upstreams));
    put(attrs, "entrypoints", sorted(route.entrypoints));
    item
}

/// The label `key`'s value, unless it is empty or was hidden.
fn label<'a>(labels: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    labels
        .get(key)?
        .as_str()
        .filter(|value| !value.is_empty() && *value != redact::REMOVED)
}

/// The routes of the `traefik.http.routers.*` labels.
fn routers(container: &Item, labels: &Map<String, Value>) -> Vec<Route> {
    if label(labels, "traefik.enable").is_some_and(|v| v.eq_ignore_ascii_case("false")) {
        return Vec::new();
    }
    // service → its port label, when it has one.
    let mut services: BTreeMap<&str, Option<u16>> = BTreeMap::new();
    for key in labels.keys() {
        let Some((service, option)) = key
            .strip_prefix("traefik.http.services.")
            .and_then(|rest| rest.split_once('.'))
        else {
            continue;
        };
        let port = services.entry(service).or_insert(None);
        if option == "loadbalancer.server.port" {
            *port = label(labels, key).and_then(|text| text.trim().parse().ok());
        }
    }
    let mut out = Vec::new();
    for key in labels.keys() {
        let Some(router) = key
            .strip_prefix("traefik.http.routers.")
            .and_then(|rest| rest.strip_suffix(".rule"))
            .filter(|router| !router.is_empty() && !router.contains('.'))
        else {
            continue;
        };
        let Some(rule) = label(labels, key) else {
            continue;
        };
        let rule = parse_rule(rule);
        let prefix = format!("traefik.http.routers.{router}.");
        let tls_options = format!("{prefix}tls.");
        let tls = match label(labels, &format!("{prefix}tls")) {
            Some(value) => value.eq_ignore_ascii_case("true"),
            None => labels.keys().any(|key| key.starts_with(&tls_options)),
        };
        let entrypoints = label(labels, &format!("{prefix}entrypoints"))
            .map(|text| words(text, &[',']))
            .unwrap_or_default();
        let upstreams = router_port(labels, &prefix, &services, container)
            .map(|port| vec![format!("{}:{port}", container.name)])
            .unwrap_or_default();
        out.push(Route {
            label: router.to_owned(),
            grammar: "router",
            hosts: rule.hosts,
            paths: rule.paths,
            tls,
            upstreams,
            entrypoints,
        });
    }
    out
}

/// The port the router whose labels start with `prefix` sends traffic to: its service's port
/// label (the service it names, or the only service declared), else the container's only port.
/// `None` when the router names a service of another provider (`api@internal`) or of another
/// container, or when several services are declared and the router names none.
fn router_port(
    labels: &Map<String, Value>,
    prefix: &str,
    services: &BTreeMap<&str, Option<u16>>,
    container: &Item,
) -> Option<u16> {
    let service = match label(labels, &format!("{prefix}service")) {
        Some(named) => {
            let named = named.strip_suffix("@docker").unwrap_or(named);
            if named.contains('@') {
                return None;
            }
            Some(*services.get(named)?)
        }
        None if services.len() > 1 => return None,
        None => services.values().next().copied(),
    };
    service.flatten().or_else(|| only_port(container))
}

/// The container's only port: its single exposed TCP port, or, when it exposes none, the single
/// container port it publishes.
fn only_port(container: &Item) -> Option<u16> {
    let exposed: BTreeSet<u16> = container
        .attrs
        .get("exposed")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter_map(|spec| {
            let (port, proto) = spec.split_once('/').unwrap_or((spec, "tcp"));
            (proto == "tcp").then(|| port.parse().ok()).flatten()
        })
        .collect();
    let ports = if exposed.is_empty() {
        container
            .attrs
            .get("ports")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter(|port| port.get("proto").and_then(Value::as_str) == Some("tcp"))
            .filter_map(|port| port.get("container").and_then(Value::as_u64))
            .filter_map(|port| u16::try_from(port).ok())
            .collect()
    } else {
        exposed
    };
    let mut ports = ports.into_iter();
    match (ports.next(), ports.next()) {
        (Some(port), None) => Some(port),
        _ => None,
    }
}

/// The non-empty words of `text` split on `separators` and whitespace.
fn words(text: &str, separators: &[char]) -> Vec<String> {
    text.split(|c: char| separators.contains(&c) || c.is_whitespace())
        .filter(|word| !word.is_empty())
        .map(str::to_owned)
        .collect()
}

/// The hosts and paths a router rule matches.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct Rule {
    /// The `Host` / `HostHeader` arguments, in the order they are written, without repeats.
    pub(crate) hosts: Vec<String>,
    /// The `Path` / `PathPrefix` arguments, in the order they are written, without repeats.
    pub(crate) paths: Vec<String>,
}

/// The matchers of a router rule: ``Host(`a`)``, ``Host(`a`, `b`)``, combinations with `||` and
/// `&&`, and ``PathPrefix(`/x`)``. Arguments may be quoted with backticks or double quotes. A
/// negated matcher (`!PathPrefix(…)`) and every other matcher are ignored.
pub(crate) fn parse_rule(rule: &str) -> Rule {
    let mut out = Rule::default();
    let mut chars = rule.chars().peekable();
    let mut negated = false;
    while let Some(c) = chars.next() {
        if c == '!' {
            negated = true;
            continue;
        }
        if !c.is_ascii_alphabetic() {
            if !c.is_whitespace() && c != '(' {
                negated = false;
            }
            continue;
        }
        let mut name = String::from(c);
        while let Some(next) = chars.next_if(char::is_ascii_alphanumeric) {
            name.push(next);
        }
        while chars.next_if(|c| c.is_whitespace()).is_some() {}
        if chars.next_if_eq(&'(').is_none() {
            negated = false;
            continue;
        }
        let mut arguments = Vec::new();
        while let Some(c) = chars.next() {
            match c {
                ')' => break,
                '`' | '"' => {
                    let argument: String = chars.by_ref().take_while(|next| *next != c).collect();
                    if !argument.is_empty() {
                        arguments.push(argument);
                    }
                }
                _ => {}
            }
        }
        let list = match name.as_str() {
            "Host" | "HostHeader" => Some(&mut out.hosts),
            "Path" | "PathPrefix" => Some(&mut out.paths),
            _ => None,
        };
        if let Some(list) = list.filter(|_| !negated) {
            for argument in arguments {
                if list.len() < MAX_NAMES && !list.contains(&argument) {
                    list.push(argument);
                }
            }
        }
        negated = false;
    }
    out
}

/// The routes of the `caddy` / `caddy_<n>` labels.
fn caddy(container: &Item, labels: &Map<String, Value>) -> Vec<Route> {
    let mut out = Vec::new();
    for key in labels.keys() {
        let numbered = key
            .strip_prefix("caddy_")
            .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()));
        if key != "caddy" && !numbered {
            continue;
        }
        let Some(addresses) = label(labels, key) else {
            continue;
        };
        let mut route = Route {
            label: key.clone(),
            grammar: "caddy",
            ..Route::default()
        };
        for word in words(addresses, &[',']).iter().take(MAX_NAMES) {
            let address = site_address(word);
            if !address.host.is_empty() && !route.hosts.contains(&address.host) {
                route.hosts.push(address.host);
            }
            route.paths.extend(address.path);
            route.tls |= address.tls;
        }
        if let Some(proxy) = label(labels, &format!("{key}.reverse_proxy")) {
            route.upstreams = caddy_upstreams(proxy, &container.name);
        }
        out.push(route);
    }
    out
}

/// One site address of a caddy label.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Address {
    /// The host name; empty for an address that is only a port (`:8080`).
    host: String,
    /// The path, when the address has one.
    path: Option<String>,
    /// Whether the proxy serves it over TLS: it names a host and is neither `http://` nor on
    /// port 80, or it is `https://`.
    tls: bool,
}

/// `[scheme://]host[:port][/path]` as an [`Address`].
fn site_address(word: &str) -> Address {
    let (scheme, rest) = match word.split_once("://") {
        Some((scheme, rest)) => (Some(scheme.to_ascii_lowercase()), rest),
        None => (None, word),
    };
    let (authority, path) = match rest.find('/') {
        Some(at) => {
            let (authority, path) = rest.split_at(at);
            (authority, Some(path))
        }
        None => (rest, None),
    };
    let (host, port) = match authority.rsplit_once(':') {
        Some((host, port)) if !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) => {
            (host, port.parse::<u16>().ok())
        }
        _ => (authority, None),
    };
    let tls = match scheme.as_deref() {
        Some("https") => true,
        Some(_) => false,
        None => !host.is_empty() && port != Some(80),
    };
    Address {
        host: host.to_owned(),
        path: path.filter(|path| *path != "/").map(str::to_owned),
        tls,
    }
}

/// The upstreams of a caddy `reverse_proxy` label: `{{upstreams [scheme] [port]}}` is
/// `<container>:<port>` (80, or 443 for `https`, without a port), any other word is an upstream
/// as written without its scheme; matchers (`/api/*`, `@name`, `*`) and placeholders are not
/// upstreams.
fn caddy_upstreams(text: &str, container: &str) -> Vec<String> {
    let mut out: BTreeSet<String> = BTreeSet::new();
    let mut rest = text;
    while let Some(start) = rest.find("{{") {
        let (before, after) = rest.split_at(start);
        literal_upstreams(before, &mut out);
        let Some(end) = after.find("}}") else {
            rest = "";
            break;
        };
        let (template, tail) = after.split_at(end);
        let mut words = template.trim_start_matches('{').split_whitespace();
        if words.next() == Some("upstreams") {
            let words: Vec<&str> = words.collect();
            let default = if words.contains(&"https") { 443 } else { 80 };
            let port = words
                .iter()
                .find_map(|word| word.parse::<u16>().ok())
                .unwrap_or(default);
            out.insert(format!("{container}:{port}"));
        }
        rest = tail.get(2..).unwrap_or_default();
    }
    literal_upstreams(rest, &mut out);
    out.into_iter().take(MAX_NAMES).collect()
}

/// The upstreams written as words in `text`.
fn literal_upstreams(text: &str, out: &mut BTreeSet<String>) {
    for word in text.split_whitespace() {
        if word.starts_with(['/', '@', '*', '{', '}']) {
            continue;
        }
        let bare = word.split_once("://").map_or(word, |(_, rest)| rest);
        let bare = bare.trim_end_matches('/');
        if !bare.is_empty() {
            out.insert(bare.to_owned());
        }
    }
}
