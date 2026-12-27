//! Where a domain points (spec 027 / H06 decision 14a): verification resolves the
//! name's `A` and `AAAA` and says whether they are the nodes serving it, a known proxy's
//! addresses (so the check names the proxy and offers the upstream-terminated mode, decision 11)
//! or something else. Cloudflare's published ranges are built in; the `proxies` setting adds
//! others.

use std::net::IpAddr;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// A proxy whose addresses verification recognises.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Proxy {
    /// Its name, as the check shows it.
    pub(crate) name: String,
    /// Its address ranges (CIDRs).
    pub(crate) ranges: Vec<String>,
}

impl Proxy {
    /// The proxy, its ranges checked.
    ///
    /// # Errors
    /// A message naming the range that is not a CIDR, or an empty name or list.
    pub(crate) fn checked(self) -> Result<Self, String> {
        if self.name.trim().is_empty() || self.ranges.is_empty() {
            return Err("a proxy needs a name and at least one range".into());
        }
        if let Some(bad) = self.ranges.iter().find(|r| cidr(r).is_none()) {
            return Err(format!("proxy {}: `{bad}` is not a CIDR", self.name));
        }
        Ok(self)
    }

    fn holds(&self, addr: IpAddr) -> bool {
        self.ranges.iter().any(|r| contains(r, addr))
    }
}

/// Cloudflare's published ranges (<https://www.cloudflare.com/ips/>).
const CLOUDFLARE: &[&str] = &[
    "173.245.48.0/20",
    "103.21.244.0/22",
    "103.22.200.0/22",
    "103.31.4.0/22",
    "141.101.64.0/18",
    "108.162.192.0/18",
    "190.93.240.0/20",
    "188.114.96.0/20",
    "197.234.240.0/22",
    "198.41.128.0/17",
    "162.158.0.0/15",
    "104.16.0.0/13",
    "104.24.0.0/14",
    "172.64.0.0/13",
    "131.0.72.0/22",
    "2400:cb00::/32",
    "2606:4700::/32",
    "2803:f800::/32",
    "2405:b500::/32",
    "2405:8100::/32",
    "2a06:98c0::/29",
    "2c0f:f248::/32",
];

/// The proxies verification knows: the built-in ones, then `more` (the `proxies` setting).
pub(crate) fn known(more: Vec<Proxy>) -> Vec<Proxy> {
    let mut out = vec![Proxy {
        name: "cloudflare".into(),
        ranges: CLOUDFLARE.iter().map(|r| (*r).to_owned()).collect(),
    }];
    out.extend(more);
    out
}

/// `range` as an address and a prefix length, when it is a CIDR.
pub(crate) fn cidr(range: &str) -> Option<(IpAddr, u8)> {
    let (ip, len) = range.trim().split_once('/')?;
    let ip: IpAddr = ip.parse().ok()?;
    let len: u8 = len.parse().ok()?;
    let max = if ip.is_ipv4() { 32 } else { 128 };
    (len <= max).then_some((ip, len))
}

/// Whether `range` (a CIDR) holds `addr`.
pub(crate) fn contains(range: &str, addr: IpAddr) -> bool {
    let Some((net, len)) = cidr(range) else {
        return false;
    };
    let (net, addr) = match (net, addr) {
        (IpAddr::V4(n), IpAddr::V4(a)) => (
            u128::from(u32::from(n)) << 96,
            u128::from(u32::from(a)) << 96,
        ),
        (IpAddr::V6(n), IpAddr::V6(a)) => (u128::from(n), u128::from(a)),
        _ => return false,
    };
    if len == 0 {
        return true;
    }
    let mask = u128::MAX << (128 - u32::from(len));
    net & mask == addr & mask
}

/// Where a name with `addresses` points, for a name the nodes at `served` serve:
/// `served`, `proxied` (with the proxy, and the offer of the upstream-terminated mode),
/// `elsewhere` or `none`.
pub(crate) fn pointing(addresses: &[IpAddr], served: &[IpAddr], proxies: &[Proxy]) -> Value {
    let listed: Vec<String> = addresses.iter().map(ToString::to_string).collect();
    let nodes: Vec<String> = served.iter().map(ToString::to_string).collect();
    if addresses.is_empty() {
        return json!({
            "state": "none",
            "hint": "the name has no A or AAAA record: point it at the nodes serving it",
        });
    }
    if addresses.iter().all(|a| served.contains(a)) {
        return json!({ "state": "served", "addresses": listed });
    }
    let proxy = addresses
        .iter()
        .filter(|a| !served.contains(a))
        .find_map(|a| proxies.iter().find(|p| p.holds(*a)));
    if let Some(p) = proxy {
        return json!({
            "state": "proxied",
            "proxy": p.name,
            "addresses": listed,
            "offer": "upstream-terminated",
            "hint": format!(
                "the name points at {}'s proxy, not at the nodes serving it, so a node cannot \
                 obtain its certificate: serve it behind the proxy (`domains.set-tls` with mode \
                 `upstream-terminated`), or turn the proxy off for this name",
                p.name
            ),
        });
    }
    json!({
        "state": "elsewhere",
        "addresses": listed,
        "served": nodes,
        "hint": if nodes.is_empty() {
            "no node serves this name yet; once one does, point the name at it".to_owned()
        } else {
            format!("the name points at addresses no node serving it has: point it at {}", nodes.join(", "))
        },
    })
}

#[cfg(test)]
mod tests {
    use super::{Proxy, cidr, contains, known, pointing};
    use std::net::IpAddr;

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    #[test]
    fn ranges_hold_their_addresses_only() {
        assert!(contains("104.16.0.0/13", ip("104.23.255.1")));
        assert!(!contains("104.16.0.0/13", ip("104.24.0.1")));
        assert!(contains("2606:4700::/32", ip("2606:4700:3033::ac43:a0e3")));
        assert!(!contains("2606:4700::/32", ip("2606:4701::1")));
        assert!(contains("0.0.0.0/0", ip("8.8.8.8")));
        assert!(contains("203.0.113.7/32", ip("203.0.113.7")));
        assert!(!contains("203.0.113.7/32", ip("203.0.113.8")));
        assert!(
            !contains("104.16.0.0/13", ip("2606:4700::1")),
            "families apart"
        );
        assert!(cidr("10.0.0.0/33").is_none());
        assert!(cidr("10.0.0.0").is_none());
        assert!(cidr("nope/8").is_none());
    }

    #[test]
    fn a_proxy_needs_a_name_and_real_ranges() {
        let p = |name: &str, ranges: &[&str]| Proxy {
            name: name.into(),
            ranges: ranges.iter().map(|r| (*r).to_owned()).collect(),
        };
        assert!(p("edge", &["192.0.2.0/24"]).checked().is_ok());
        assert!(p("", &["192.0.2.0/24"]).checked().is_err());
        assert!(p("edge", &[]).checked().is_err());
        assert!(
            p("edge", &["192.0.2.0/24", "192.0.2.0/40"])
                .checked()
                .unwrap_err()
                .contains("192.0.2.0/40")
        );
    }

    #[test]
    fn the_check_names_where_a_name_points() {
        let proxies = known(vec![Proxy {
            name: "edge".into(),
            ranges: vec!["198.51.100.0/24".into()],
        }]);
        let node = [ip("203.0.113.10"), ip("2001:db8::10")];
        assert_eq!(pointing(&[], &node, &proxies)["state"], "none");
        assert_eq!(
            pointing(&[ip("203.0.113.10")], &node, &proxies)["state"],
            "served"
        );
        let cf = pointing(&[ip("104.21.3.4"), ip("172.67.1.2")], &node, &proxies);
        assert_eq!(
            (&cf["state"], &cf["proxy"], &cf["offer"]),
            (
                &"proxied".into(),
                &"cloudflare".into(),
                &"upstream-terminated".into()
            )
        );
        assert!(cf["hint"].as_str().unwrap().contains("domains.set-tls"));
        assert_eq!(
            pointing(&[ip("198.51.100.9")], &node, &proxies)["proxy"],
            "edge"
        );
        let other = pointing(&[ip("192.0.2.1")], &node, &proxies);
        assert_eq!(other["state"], "elsewhere");
        assert!(other["hint"].as_str().unwrap().contains("203.0.113.10"));
        assert!(
            pointing(&[ip("192.0.2.1")], &[], &proxies)["hint"]
                .as_str()
                .unwrap()
                .contains("no node serves")
        );
    }
}
