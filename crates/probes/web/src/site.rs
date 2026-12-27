//! The `site` item all three servers report, built from the [`Site`] their parsers return.

use std::collections::BTreeMap;

use ever_one_discovery_api::inventory::{MAX_ATTRS_BYTES, MAX_NAME, key_of, rel};
use ever_one_discovery_api::{Host, Item, kinds, redact};
use serde_json::{Map, Value, json};

use crate::certificates::certificate_item;
use crate::files::clip;
use crate::{MAX_LOCATIONS, MAX_SITES};

/// The most names one site keeps.
const MAX_NAMES: usize = 100;
/// The most upstreams one site keeps.
const MAX_UPSTREAMS: usize = 100;
/// The most listeners one site keeps.
const MAX_LISTEN: usize = 32;
/// The most certificates one site keeps.
const MAX_SITE_CERTIFICATES: usize = 4;
/// How large a site's attributes may grow before the longest lists are cut, leaving room under
/// the inventory's own bound.
const ATTRS_BUDGET: usize = MAX_ATTRS_BYTES - 2 * 1024;

/// One listener of a site.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Listen {
    /// The address it binds, when it names one (`127.0.0.1`, `[::]`, `unix:/run/x.sock`).
    pub(crate) address: Option<String>,
    /// The port; 0 for a Unix socket.
    pub(crate) port: u16,
    /// It speaks TLS.
    pub(crate) tls: bool,
    /// It is the default server of its port.
    pub(crate) default: bool,
}

impl Listen {
    /// A listener on `port`, without an address.
    pub(crate) const fn port(port: u16, tls: bool) -> Self {
        Self {
            address: None,
            port,
            tls,
            default: false,
        }
    }
}

/// A part of a site that proxies somewhere.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Location {
    /// The path, matcher or pattern it applies to.
    pub(crate) path: String,
    /// Where it sends requests, as written (user-info removed).
    pub(crate) to: String,
}

/// A virtual host as a parser found it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Site {
    /// The names it answers to, in order, without duplicates.
    pub(crate) names: Vec<String>,
    /// Where it listens.
    pub(crate) listen: Vec<Listen>,
    /// Its document root.
    pub(crate) root: Option<String>,
    /// The distinct upstream addresses (`host:port`, `unix:/path`), user-info removed.
    pub(crate) upstreams: Vec<String>,
    /// Its parts that proxy somewhere.
    pub(crate) locations: Vec<Location>,
    /// The certificate files it is configured with; the first is `certificate`.
    pub(crate) certificates: Vec<String>,
    /// Where it sends every request, when it only redirects.
    pub(crate) redirect: Option<String>,
    /// The configuration file that defines it.
    pub(crate) file: String,
    /// An nginx `stream` server (TCP/UDP, no names).
    pub(crate) stream: bool,
    /// Caddy's `tls internal`.
    pub(crate) tls_internal: bool,
    /// TLS switched on by a directive of the block (`ssl on`, `SSLEngine on`).
    pub(crate) tls: bool,
}

impl Site {
    /// A site defined in `file`.
    pub(crate) fn in_file(file: &str) -> Self {
        Self {
            file: clip(file),
            ..Self::default()
        }
    }

    /// Adds the name `name`; `_`, empty names and repeats are left out.
    pub(crate) fn add_name(&mut self, name: &str) {
        let name = clip(name.trim());
        if name.is_empty() || name == "_" || self.names.contains(&name) {
            return;
        }
        if self.names.len() < MAX_NAMES {
            self.names.push(name);
        }
    }

    /// Adds a listener; an equal one is not added twice.
    pub(crate) fn add_listen(&mut self, mut listen: Listen) {
        listen.address = listen.address.map(|address| clip(&address));
        if !self.listen.contains(&listen) && self.listen.len() < MAX_LISTEN {
            self.listen.push(listen);
        }
    }

    /// Adds the upstream `address`, without user-info.
    pub(crate) fn add_upstream(&mut self, address: &str) {
        let address = clip(&redact::url(address.trim()));
        if address.is_empty() || self.upstreams.contains(&address) {
            return;
        }
        if self.upstreams.len() < MAX_UPSTREAMS {
            self.upstreams.push(address);
        }
    }

    /// Adds a part at `path` that proxies to `to`.
    pub(crate) fn add_location(&mut self, path: &str, to: &str) {
        let location = Location {
            path: clip(path),
            to: clip(&redact::url(to)),
        };
        if !self.locations.contains(&location) && self.locations.len() < MAX_LOCATIONS {
            self.locations.push(location);
        }
    }

    /// Adds a certificate file. Inline certificates (nginx `data:`) are not files and are left
    /// out.
    pub(crate) fn add_certificate(&mut self, path: &str) {
        let path = clip(path.trim());
        if path.is_empty() || path.starts_with("data:") || self.certificates.contains(&path) {
            return;
        }
        if self.certificates.len() < MAX_SITE_CERTIFICATES {
            self.certificates.push(path);
        }
    }

    /// Sets the document root unless one is set.
    pub(crate) fn set_root(&mut self, root: &str) {
        if self.root.is_none() && !root.trim().is_empty() {
            self.root = Some(clip(root.trim()));
        }
    }

    /// Sets the redirect target.
    pub(crate) fn set_redirect(&mut self, target: &str) {
        self.redirect = Some(clip(&redact::url(target)));
    }

    /// Whether anything of the site speaks TLS.
    pub(crate) fn uses_tls(&self) -> bool {
        self.tls
            || self.tls_internal
            || !self.certificates.is_empty()
            || self.listen.iter().any(|listen| listen.tls)
    }

    /// Applies a block-wide `tls` switch to every listener.
    pub(crate) fn finish(&mut self) {
        if self.tls {
            for listen in &mut self.listen {
                listen.tls = true;
            }
        }
    }

    /// The ports it listens on, in order, without repeats.
    fn ports(&self) -> Vec<String> {
        let mut ports: Vec<String> = Vec::new();
        for listen in &self.listen {
            let port = listen.port.to_string();
            if !ports.contains(&port) {
                ports.push(port);
            }
        }
        ports
    }
}

/// The items of `sites` of the server `proxy`, found by the probe `probe`: one `site` each, plus
/// one `certificate` for every configured certificate file that can be read.
pub(crate) fn items(proxy: &str, probe: &str, sites: &[Site], host: &Host) -> Vec<Item> {
    let mut seen: BTreeMap<String, usize> = BTreeMap::new();
    let mut out = Vec::new();
    let mut certificates: Vec<&str> = Vec::new();
    for site in sites.iter().take(MAX_SITES) {
        let native = format!(
            "{proxy}/{}/{}",
            site.names.first().map_or("_", String::as_str),
            site.ports().join(",")
        );
        let count = seen.entry(native.clone()).or_insert(0);
        *count += 1;
        let native = if *count > 1 {
            format!("{native}#{count}")
        } else {
            native
        };
        let mut item = site_item(proxy, &native, site);
        probe.clone_into(&mut item.probe);
        out.push(item);
        for path in &site.certificates {
            if !certificates.contains(&path.as_str()) {
                certificates.push(path);
            }
        }
    }
    for path in certificates {
        if let Some(mut item) = certificate_item(host, path) {
            probe.clone_into(&mut item.probe);
            out.push(item);
        }
    }
    out
}

/// The `site` item of `site`, under the native name `native`.
fn site_item(proxy: &str, native: &str, site: &Site) -> Item {
    let name = if site.stream {
        site.listen
            .first()
            .map_or_else(|| "stream".to_owned(), |listen| format!(":{}", listen.port))
    } else {
        site.names
            .first()
            .map_or_else(|| "default".to_owned(), |name| display(name))
    };
    let listen: Vec<Value> = site
        .listen
        .iter()
        .map(|listen| {
            let mut entry = Map::new();
            if let Some(address) = &listen.address {
                entry.insert("address".into(), address.clone().into());
            }
            entry.insert("port".into(), listen.port.into());
            entry.insert("tls".into(), listen.tls.into());
            entry.insert("default".into(), listen.default.into());
            Value::Object(entry)
        })
        .collect();
    let locations: Vec<Value> = site
        .locations
        .iter()
        .map(|location| json!({ "path": location.path, "to": location.to }))
        .collect();
    let mut item = Item::new(kinds::SITE, native, name)
        .attr("proxy", proxy)
        .attr("names", site.names.clone())
        .attr("listen", listen)
        .attr("tls", site.uses_tls())
        .attr("root", site.root.clone())
        .attr("upstreams", site.upstreams.clone())
        .attr("locations", locations)
        .attr("certificate", site.certificates.first().cloned())
        .attr("redirect", site.redirect.clone())
        .attr("file", site.file.clone());
    if site.stream {
        item = item.attr("stream", true);
    }
    if site.tls_internal {
        item = item.attr("tls_internal", true);
    }
    for path in &site.certificates {
        item.add_link(rel::SECURED_BY, key_of(kinds::CERTIFICATE, path));
    }
    fit(&mut item, &["locations", "upstreams", "names", "listen"]);
    item
}

/// A name as an item shows it: no control characters, at most the inventory's name length.
pub(crate) fn display(text: &str) -> String {
    let shown: String = text
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(MAX_NAME)
        .collect();
    let shown = shown.trim();
    if shown.is_empty() {
        "default".to_owned()
    } else {
        shown.to_owned()
    }
}

/// Cuts the longest of the list attributes `lists` until the item's attributes fit the
/// inventory's bound, and marks the item `truncated` when it did.
pub(crate) fn fit(item: &mut Item, lists: &[&str]) {
    let size = |item: &Item| serde_json::to_vec(&item.attrs).map_or(usize::MAX, |b| b.len());
    let mut cut = false;
    while size(item) > ATTRS_BUDGET {
        let longest = lists
            .iter()
            .filter_map(|name| {
                let list = item.attrs.get(*name)?.as_array()?;
                (!list.is_empty()).then(|| (serde_json::to_vec(list).map_or(0, |b| b.len()), *name))
            })
            .max();
        let Some((_, name)) = longest else { break };
        if let Some(Value::Array(list)) = item.attrs.get_mut(name) {
            list.pop();
            cut = true;
        }
    }
    if cut {
        item.attrs.insert("truncated".into(), true.into());
    }
}

#[cfg(test)]
mod tests {
    use ever_one_discovery_api::Host;

    use super::{Listen, Site, display, items};

    fn site(names: &[&str], ports: &[u16]) -> Site {
        let mut site = Site::in_file("/etc/x.conf");
        for name in names {
            site.add_name(name);
        }
        for port in ports {
            site.add_listen(Listen::port(*port, *port == 443));
        }
        site
    }

    #[test]
    fn native_names_carry_the_first_name_and_ports_and_collide_in_order() {
        let host = Host::at("does-not-exist");
        let sites = [
            site(&["shop.example", "www.shop.example"], &[443, 80, 443]),
            site(&[], &[8080]),
            site(&[], &[8080]),
            site(&["_", ""], &[8080]),
        ];
        let found = items("nginx", "sites.nginx", &sites, &host);
        let keys: Vec<&str> = found.iter().map(|i| i.key.as_str()).collect();
        assert_eq!(
            keys,
            vec![
                "site:nginx/shop.example/443,80",
                "site:nginx/_/8080",
                "site:nginx/_/8080#2",
                "site:nginx/_/8080#3",
            ]
        );
        assert_eq!(found[0].name, "shop.example");
        assert_eq!(found[1].name, "default");
        assert_eq!(found[0].attrs["tls"], true);
        assert_eq!(found[1].attrs["tls"], false);
        assert_eq!(found[3].attrs["names"], serde_json::json!([]));
        assert_eq!(found[0].probe, "sites.nginx");
    }

    #[test]
    fn a_huge_site_is_cut_to_fit_the_inventory() {
        let host = Host::at("does-not-exist");
        let mut big = site(&["a.example"], &[80]);
        for n in 0..50 {
            big.add_location(&format!("/{n}/{}", "x".repeat(480)), &"y".repeat(500));
        }
        let found = items("nginx", "sites.nginx", &[big], &host);
        let size = serde_json::to_vec(&found[0].attrs).unwrap().len();
        assert!(size <= ever_one_discovery_api::inventory::MAX_ATTRS_BYTES);
        assert_eq!(found[0].attrs["truncated"], true);
    }

    #[test]
    fn displayed_names_are_printable() {
        assert_eq!(display("a\u{7}b"), "a b");
        assert_eq!(display(&"n".repeat(300)).len(), 200);
        assert_eq!(display("  "), "default");
    }
}
