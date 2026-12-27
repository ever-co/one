//! Who is calling, by address: the one rule every rate limit and session list uses.
//!
//! A forwarding header (`cf-connecting-ip`, `x-real-ip`, `x-forwarded-for`) is text the client can
//! write, so it is believed only from a peer the operator trusts to have written it
//! ([`ClientAddressRule`], `ONE_TRUSTED_PROXIES`; spec 007 T7). From anyone else, the socket peer
//! is the caller. The server reads the rule once, from its configuration, and hands it to every
//! request; no plugin reads the environment for it.

use std::convert::Infallible;
use std::fmt;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

use axum::extract::connect_info::MockConnectInfo;
use axum::extract::{ConnectInfo, FromRequestParts};
use axum::http::request::Parts;
use axum::http::{Extensions, HeaderMap};

/// Which peers may name the client address in a forwarding header, and which header they write.
/// The server puts it in every request's extensions; without one, the default holds: only a
/// proxy on this machine (a loopback peer, or an in-process call) is believed.
///
/// - `ONE_TRUSTED_PROXIES` — the peers: address ranges (`10.0.0.0/8, 2001:db8::/32,
///   192.0.2.7`), `none` (no header is believed; the peer is always the caller), or `*` (any
///   peer: only for an origin nothing reaches except through the proxy, such as a Cloudflare
///   Tunnel). Off loopback, `serve` refuses to start without it.
/// - `ONE_CLIENT_IP_HEADER` — the one header those proxies write (`cf-connecting-ip` behind
///   Cloudflare). Without it, `cf-connecting-ip`, then `x-real-ip`, then `x-forwarded-for` are
///   read. A trusted proxy passes on a header the client wrote unless it overwrites it, so name
///   the one your proxy writes, and make sure every path in goes through it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ClientAddressRule {
    header: Option<String>,
    proxies: Proxies,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
enum Proxies {
    /// `ONE_TRUSTED_PROXIES` unset: a proxy on this machine (local development).
    #[default]
    Loopback,
    /// `none`.
    Nobody,
    /// `*`.
    Anyone,
    /// A list of ranges.
    Ranges(Vec<Range>),
}

impl ClientAddressRule {
    /// The rule from `ONE_CLIENT_IP_HEADER` and `ONE_TRUSTED_PROXIES` (either unset or blank is
    /// `None`).
    ///
    /// # Errors
    /// A proxy entry that is neither an address nor a range, with the entry named.
    pub fn parse(header: Option<&str>, proxies: Option<&str>) -> Result<Self, String> {
        let header = header
            .map(|h| h.trim().to_ascii_lowercase())
            .filter(|h| !h.is_empty());
        let proxies = match proxies.map(str::trim).filter(|p| !p.is_empty()) {
            None => Proxies::Loopback,
            Some(p) if p.eq_ignore_ascii_case("none") => Proxies::Nobody,
            Some("*") => Proxies::Anyone,
            Some(list) => Proxies::Ranges(
                list.split(',')
                    .map(str::trim)
                    .filter(|e| !e.is_empty())
                    .map(|e| {
                        Range::parse(e).ok_or_else(|| {
                            format!("`{e}` is not an address or a range (10.0.0.0/8)")
                        })
                    })
                    .collect::<Result<_, _>>()?,
            ),
        };
        Ok(Self { header, proxies })
    }

    /// Whether the operator said who the proxies are (`ONE_TRUSTED_PROXIES` is set). Off
    /// loopback, `serve` needs it.
    #[must_use]
    pub fn configured(&self) -> bool {
        self.proxies != Proxies::Loopback
    }

    /// The header the trusted proxies write, if the operator named one.
    #[must_use]
    pub fn header(&self) -> Option<&str> {
        self.header.as_deref()
    }

    /// Whether a forwarding header is believed at all (some peer may write one).
    #[must_use]
    pub fn believes_any_header(&self) -> bool {
        self.proxies != Proxies::Nobody
    }

    /// Whether `peer` (none: an in-process call) may name the client.
    fn trusts(&self, peer: Option<IpAddr>) -> bool {
        match (&self.proxies, peer) {
            (Proxies::Nobody, _) | (Proxies::Ranges(_), None) => false,
            (Proxies::Anyone, _) | (Proxies::Loopback, None) => true,
            (Proxies::Loopback, Some(peer)) => peer.is_loopback(),
            (Proxies::Ranges(ranges), Some(peer)) => ranges.iter().any(|r| r.contains(peer)),
        }
    }

    /// Whether one hop of a forwarding list is itself a trusted proxy (skipped on the way left).
    fn is_proxy(&self, hop: IpAddr) -> bool {
        match &self.proxies {
            Proxies::Loopback => hop.is_loopback(),
            Proxies::Ranges(ranges) => ranges.iter().any(|r| r.contains(hop)),
            Proxies::Nobody | Proxies::Anyone => false,
        }
    }
}

/// An address range: `192.0.2.0/24`, `2001:db8::/32`, or one address.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Range {
    net: IpAddr,
    bits: u8,
}

impl Range {
    fn parse(entry: &str) -> Option<Self> {
        let (addr, bits) = match entry.split_once('/') {
            Some((addr, bits)) => (addr.trim(), Some(bits.trim())),
            None => (entry, None),
        };
        let net: IpAddr = addr.parse().ok()?;
        let max = if net.is_ipv4() { 32 } else { 128 };
        let bits = match bits {
            Some(bits) => bits.parse::<u8>().ok().filter(|b| *b <= max)?,
            None => max,
        };
        Some(Self { net, bits })
    }

    fn contains(self, ip: IpAddr) -> bool {
        match (self.net, ip.to_canonical()) {
            (IpAddr::V4(net), IpAddr::V4(ip)) => {
                let mask = u32::MAX.checked_shl(32 - u32::from(self.bits)).unwrap_or(0);
                u32::from(net) & mask == u32::from(ip) & mask
            }
            (IpAddr::V6(net), IpAddr::V6(ip)) => {
                let mask = u128::MAX
                    .checked_shl(128 - u32::from(self.bits))
                    .unwrap_or(0);
                u128::from(net) & mask == u128::from(ip) & mask
            }
            _ => false,
        }
    }
}

/// The client address of a request, parsed. `None` when no address is known: an in-process call
/// that names none, or a header that should name one and holds something else. Every caller
/// without an address shares one rate-limit key, so text a client writes never becomes a key or
/// reaches a log.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClientIp(pub Option<IpAddr>);

impl ClientIp {
    /// The key one caller is rate-limited under: an IPv4 address, or an IPv6 /64 (one
    /// subscriber's network, which a client may rotate through). An IPv4 address reached through
    /// NAT64 (`64:ff9b::/96`, or the local-use `64:ff9b:1::/96`) is that IPv4 address.
    #[must_use]
    pub fn rate_key(self) -> String {
        match self.0.map(unwrapped) {
            Some(IpAddr::V4(ip)) => ip.to_string(),
            Some(IpAddr::V6(ip)) => format!("{}/64", prefix(ip, 4)),
            None => UNKNOWN.into(),
        }
    }

    /// The network a caller belongs to, for what a whole network shares: an IPv4 /24, or an IPv6
    /// /48 (what one site, or one free tunnel, is given). Unrelated people can share one: a
    /// carrier's NAT, a cloud provider's range, a mobile carrier's /48.
    #[must_use]
    pub fn network_key(self) -> String {
        match self.0.map(unwrapped) {
            Some(IpAddr::V4(ip)) => {
                let [a, b, c, _] = ip.octets();
                format!("{a}.{b}.{c}.0/24")
            }
            Some(IpAddr::V6(ip)) => format!("{}/48", prefix(ip, 3)),
            None => UNKNOWN.into(),
        }
    }

    /// The address as text, for what stores it (the session list).
    #[must_use]
    pub fn address(self) -> Option<String> {
        self.0.map(|ip| ip.to_string())
    }
}

/// The address, or `unknown`: what a log line shows.
impl fmt::Display for ClientIp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 {
            Some(ip) => ip.fmt(f),
            None => f.write_str(UNKNOWN),
        }
    }
}

impl<S: Send + Sync> FromRequestParts<S> for ClientIp {
    type Rejection = Infallible;

    fn from_request_parts(
        parts: &mut Parts,
        _state: &S,
    ) -> impl Future<Output = Result<Self, Self::Rejection>> + Send {
        std::future::ready(Ok(client_ip(&parts.headers, &parts.extensions)))
    }
}

/// The one key and label for a caller without an address.
const UNKNOWN: &str = "unknown";

/// The client address, by the request's [`ClientAddressRule`] (the default without one). From a
/// peer the rule trusts: its header (`ONE_CLIENT_IP_HEADER`), or else `cf-connecting-ip`, then
/// `x-real-ip`, then `x-forwarded-for`. Every line of the header is read, and its hops from the
/// right, past the trusted proxies' own: the left ones are the client's to write. With no such
/// header, or from a peer the rule does not trust, the socket peer (`serve` provides it) is the
/// caller.
#[must_use]
pub fn client_ip(headers: &HeaderMap, extensions: &Extensions) -> ClientIp {
    let default = ClientAddressRule::default();
    let rule = extensions.get::<ClientAddressRule>().unwrap_or(&default);
    client_ip_with(headers, extensions, rule)
}

fn client_ip_with(
    headers: &HeaderMap,
    extensions: &Extensions,
    rule: &ClientAddressRule,
) -> ClientIp {
    let peer = extensions
        .get::<ConnectInfo<SocketAddr>>()
        .map(|c| c.0)
        .or_else(|| extensions.get::<MockConnectInfo<SocketAddr>>().map(|c| c.0))
        // On a dual-stack bind an IPv4 client arrives as `::ffff:a.b.c.d`.
        .map(|peer| peer.ip().to_canonical());
    if !rule.trusts(peer) {
        return ClientIp(peer);
    }
    ClientIp(match named(headers, rule) {
        Named::Address(ip) => Some(ip),
        Named::Unreadable => None,
        Named::Nothing => peer,
    })
}

/// What the forwarding headers say about the caller.
enum Named {
    Nothing,
    Address(IpAddr),
    Unreadable,
}

fn named(headers: &HeaderMap, rule: &ClientAddressRule) -> Named {
    let found = match rule.header() {
        Some(header) => hops(headers, header),
        None => hops(headers, "cf-connecting-ip")
            .or_else(|| hops(headers, "x-real-ip"))
            .or_else(|| hops(headers, "x-forwarded-for")),
    };
    let Some(hops) = found else {
        return Named::Nothing;
    };
    // From the right: the nearest proxy wrote the last hop. Hops that are trusted proxies
    // themselves (a chain of them) are passed; the first that is not is the client. If every hop
    // is a proxy, the leftmost is the best there is.
    let mut parsed = Vec::with_capacity(hops.len());
    for hop in &hops {
        match parse(hop) {
            Some(ip) => parsed.push(ip),
            None => return Named::Unreadable,
        }
    }
    parsed
        .iter()
        .rev()
        .find(|ip| !rule.is_proxy(**ip))
        .or_else(|| parsed.first())
        .map_or(Named::Nothing, |ip| Named::Address(*ip))
}

/// Every hop `name` lists, over all its lines in order (a proxy that appends writes a line of its
/// own after the client's), empty ones dropped. `None` when the header lists none. A line that is
/// not text is one hop that is not an address.
fn hops(headers: &HeaderMap, name: &str) -> Option<Vec<String>> {
    let hops: Vec<String> = headers
        .get_all(name)
        .iter()
        .flat_map(|line| {
            line.to_str().map_or_else(
                |_| vec!["?".to_owned()],
                |l| {
                    l.split(',')
                        .map(str::trim)
                        .filter(|h| !h.is_empty())
                        .map(str::to_owned)
                        .collect()
                },
            )
        })
        .collect();
    (!hops.is_empty()).then_some(hops)
}

/// An address as a header names it: bare (`192.0.2.1`, `2001:db8::1`), bracketed, or with a port
/// (`192.0.2.1:4711`, `[2001:db8::1]:443`).
fn parse(value: &str) -> Option<IpAddr> {
    value
        .parse::<IpAddr>()
        .ok()
        .or_else(|| value.parse::<SocketAddr>().ok().map(|s| s.ip()))
        .or_else(|| {
            value
                .strip_prefix('[')
                .and_then(|v| v.strip_suffix(']'))
                .and_then(|v| v.parse().ok())
        })
        .map(|ip: IpAddr| ip.to_canonical())
}

/// The address a limit applies to: an IPv4 address mapped into IPv6, or reached through NAT64
/// (the well-known `64:ff9b::/96`, or the local-use `64:ff9b:1::/96` of RFC 8215), is that IPv4
/// address.
fn unwrapped(ip: IpAddr) -> IpAddr {
    match ip.to_canonical() {
        IpAddr::V6(v6) if matches!(v6.segments()[..6], [0x64, 0xff9b, 0 | 1, 0, 0, 0]) => {
            let [.., a, b, c, d] = v6.octets();
            IpAddr::V4(Ipv4Addr::new(a, b, c, d))
        }
        ip => ip,
    }
}

/// The first `segments` 16-bit groups of `ip`, the rest zero.
fn prefix(ip: Ipv6Addr, segments: usize) -> Ipv6Addr {
    let mut s = ip.segments();
    for group in s.iter_mut().skip(segments) {
        *group = 0;
    }
    Ipv6Addr::from(s)
}

#[cfg(test)]
mod tests {
    use std::net::{IpAddr, SocketAddr};

    use axum::extract::ConnectInfo;
    use axum::http::{Extensions, HeaderMap, HeaderValue};

    use super::{ClientAddressRule, ClientIp, client_ip, client_ip_with};

    fn headers(pairs: &[(&'static str, &'static str)]) -> HeaderMap {
        let mut h = HeaderMap::new();
        for (k, v) in pairs {
            h.append(*k, HeaderValue::from_static(v));
        }
        h
    }

    fn peer(addr: &str) -> Extensions {
        let mut extensions = Extensions::new();
        extensions.insert(ConnectInfo(addr.parse::<SocketAddr>().unwrap()));
        extensions
    }

    fn rule(header: Option<&str>, proxies: Option<&str>) -> ClientAddressRule {
        ClientAddressRule::parse(header, proxies).unwrap()
    }

    /// In process (no peer), under the default rule.
    fn ip(h: &HeaderMap, header: Option<&str>) -> Option<String> {
        client_ip_with(h, &Extensions::new(), &rule(header, None)).address()
    }

    fn from(h: &HeaderMap, peer_addr: &str, r: &ClientAddressRule) -> Option<String> {
        client_ip_with(h, &peer(peer_addr), r).address()
    }

    fn key(addr: &str) -> String {
        ClientIp(Some(addr.parse().unwrap())).rate_key()
    }

    #[test]
    fn the_last_hop_not_the_one_the_client_wrote() {
        let h = headers(&[("x-forwarded-for", "6.6.6.6, 10.0.0.1, 203.0.113.9")]);
        assert_eq!(ip(&h, None).as_deref(), Some("203.0.113.9"));
        let h = headers(&[
            ("cf-connecting-ip", "198.51.100.7"),
            ("x-forwarded-for", "6.6.6.6"),
        ]);
        assert_eq!(ip(&h, None).as_deref(), Some("198.51.100.7"));
        assert_eq!(ip(&HeaderMap::new(), None), None);
    }

    #[test]
    fn a_line_the_proxy_appends_wins_over_the_clients() {
        // HAProxy's `option forwardfor` appends a line of its own after the client's.
        let h = headers(&[
            ("x-forwarded-for", "6.6.6.6"),
            ("x-forwarded-for", "203.0.113.9"),
        ]);
        assert_eq!(ip(&h, None).as_deref(), Some("203.0.113.9"));
        assert_eq!(
            ip(&h, Some("x-forwarded-for")).as_deref(),
            Some("203.0.113.9")
        );
        // An empty line of the client's is no reason to fall back to the peer (the proxy).
        let h = headers(&[("x-forwarded-for", ""), ("x-forwarded-for", "203.0.113.9")]);
        assert_eq!(
            from(&h, "127.0.0.1:1", &rule(None, None)).as_deref(),
            Some("203.0.113.9")
        );
        let h = headers(&[("x-real-ip", "6.6.6.6"), ("x-real-ip", "192.0.2.4")]);
        assert_eq!(ip(&h, Some("x-real-ip")).as_deref(), Some("192.0.2.4"));
    }

    #[test]
    fn a_trusted_header_is_the_only_one_believed() {
        let h = headers(&[("cf-connecting-ip", "6.6.6.6"), ("x-real-ip", "192.0.2.4")]);
        assert_eq!(ip(&h, Some("x-real-ip")).as_deref(), Some("192.0.2.4"));
        let h = headers(&[("cf-connecting-ip", "6.6.6.6")]);
        assert_eq!(ip(&h, Some("x-real-ip")), None);
    }

    #[test]
    fn only_a_trusted_peer_names_the_client() {
        let h = headers(&[("cf-connecting-ip", "198.51.100.7")]);
        // The default: a proxy on this machine only.
        let local = rule(None, None);
        assert_eq!(
            from(&h, "127.0.0.1:40000", &local).as_deref(),
            Some("198.51.100.7")
        );
        assert_eq!(
            from(&h, "203.0.113.50:40000", &local).as_deref(),
            Some("203.0.113.50"),
            "a caller that reaches the server directly is its own address"
        );
        // A configured range.
        let ingress = rule(
            Some("cf-connecting-ip"),
            Some("10.42.0.0/16, 2001:db8::/32"),
        );
        assert!(ingress.configured());
        assert_eq!(
            from(&h, "10.42.7.9:40000", &ingress).as_deref(),
            Some("198.51.100.7")
        );
        assert_eq!(
            from(&h, "[::ffff:10.42.7.9]:40000", &ingress).as_deref(),
            Some("198.51.100.7"),
            "an IPv4 proxy on a dual-stack bind"
        );
        assert_eq!(
            from(&h, "10.43.0.1:40000", &ingress).as_deref(),
            Some("10.43.0.1")
        );
        assert_eq!(
            client_ip_with(&h, &Extensions::new(), &ingress).address(),
            None,
            "with a list, an unknown peer is no proxy"
        );
        // `none` and `*`.
        let nobody = rule(None, Some("none"));
        assert_eq!(
            from(&h, "127.0.0.1:1", &nobody).as_deref(),
            Some("127.0.0.1")
        );
        assert!(!nobody.believes_any_header());
        let anyone = rule(Some("cf-connecting-ip"), Some("*"));
        assert_eq!(
            from(&h, "203.0.113.50:1", &anyone).as_deref(),
            Some("198.51.100.7")
        );
        assert!(ClientAddressRule::parse(None, Some("10.0.0.0/33")).is_err());
        assert!(ClientAddressRule::parse(None, Some("ingress")).is_err());
        assert!(!rule(Some("cf-connecting-ip"), None).configured());
    }

    #[test]
    fn hops_written_by_trusted_proxies_are_passed() {
        // Cloudflare writes the client, the ingress appends Cloudflare's edge.
        let h = headers(&[("x-forwarded-for", "6.6.6.6, 198.51.100.7, 173.245.48.9")]);
        let chain = rule(Some("x-forwarded-for"), Some("10.0.0.0/8, 173.245.48.0/20"));
        assert_eq!(
            from(&h, "10.0.0.2:1", &chain).as_deref(),
            Some("198.51.100.7")
        );
        let h = headers(&[("x-forwarded-for", "10.0.0.3, 10.0.0.4")]);
        assert_eq!(
            from(&h, "10.0.0.2:1", &chain).as_deref(),
            Some("10.0.0.3"),
            "every hop a proxy: the leftmost"
        );
    }

    #[test]
    fn the_rule_comes_from_the_request() {
        let h = headers(&[("cf-connecting-ip", "198.51.100.7")]);
        let mut extensions = peer("203.0.113.50:1");
        assert_eq!(
            client_ip(&h, &extensions).address().as_deref(),
            Some("203.0.113.50"),
            "the default rule: a remote peer is no proxy"
        );
        extensions.insert(rule(None, Some("203.0.113.0/24")));
        assert_eq!(
            client_ip(&h, &extensions).address().as_deref(),
            Some("198.51.100.7")
        );
    }

    #[test]
    fn the_header_wins_over_the_peer_and_without_one_the_peer_is_the_caller() {
        let local = rule(None, None);
        let h = headers(&[("cf-connecting-ip", "198.51.100.7")]);
        assert_eq!(
            from(&h, "127.0.0.2:40000", &local).as_deref(),
            Some("198.51.100.7")
        );
        // The trusted header is missing: the request did not come through the proxy, so the peer
        // is the caller.
        let h = headers(&[("x-real-ip", "6.6.6.6")]);
        assert_eq!(
            from(&h, "127.0.0.2:40000", &rule(Some("cf-connecting-ip"), None)).as_deref(),
            Some("127.0.0.2")
        );
        assert_eq!(
            from(&HeaderMap::new(), "[::ffff:203.0.113.5]:40000", &local).as_deref(),
            Some("203.0.113.5"),
            "an IPv4 client on a dual-stack bind"
        );
    }

    #[test]
    fn only_an_address_is_believed_and_a_port_is_dropped() {
        // A header that names no address does not fall back to the peer: the request came
        // through the proxy, which is the peer.
        let local = rule(None, None);
        let ask = |h: &HeaderMap| from(h, "127.0.0.1:1", &local);
        for (value, parsed) in [
            ("192.0.2.1:4711", Some("192.0.2.1")),
            ("[2001:db8::1]:443", Some("2001:db8::1")),
            ("[2001:db8::1]", Some("2001:db8::1")),
            ("::ffff:192.0.2.1", Some("192.0.2.1")),
            ("not an address", None),
        ] {
            let mut h = HeaderMap::new();
            h.insert("cf-connecting-ip", HeaderValue::from_str(value).unwrap());
            assert_eq!(ask(&h).as_deref(), parsed, "{value}");
        }
        let mut h = HeaderMap::new();
        h.insert(
            "cf-connecting-ip",
            HeaderValue::from_bytes(b"\xff\xfe").unwrap(),
        );
        assert_eq!(ask(&h), None, "not even text");
        let one = headers(&[("cf-connecting-ip", "garbage-1")]);
        let two = headers(&[("cf-connecting-ip", "garbage-2")]);
        let (one, two) = (
            client_ip_with(&one, &Extensions::new(), &local),
            client_ip_with(&two, &Extensions::new(), &local),
        );
        assert_eq!(one.rate_key(), two.rate_key(), "one bucket for all of them");
        assert_eq!(one.to_string(), "unknown", "and no client text in a log");
    }

    #[test]
    fn an_ipv6_caller_is_limited_by_its_slash_64_and_its_network_by_its_slash_48() {
        assert_eq!(key("2001:db8:1:2:aaaa:bbbb:cccc:dddd"), "2001:db8:1:2::/64");
        assert_eq!(key("2001:db8:1:2::9"), key("2001:db8:1:2:ffff::1"));
        assert_ne!(key("2001:db8:1:2::9"), key("2001:db8:1:3::9"));
        assert_eq!(key("203.0.113.9"), "203.0.113.9");
        assert_eq!(key("64:ff9b::203.0.113.9"), "203.0.113.9", "NAT64");
        assert_eq!(
            key("64:ff9b:1::203.0.113.9"),
            "203.0.113.9",
            "NAT64, local use (RFC 8215)"
        );
        assert_ne!(
            key("64:ff9b:1::203.0.113.9"),
            key("64:ff9b:1::198.51.100.9")
        );
        let net = |a: &str| ClientIp(Some(a.parse::<IpAddr>().unwrap())).network_key();
        assert_eq!(net("2001:db8:1:2::9"), "2001:db8:1::/48");
        assert_eq!(net("2001:db8:1:ffff::9"), net("2001:db8:1:2::9"));
        assert_eq!(net("203.0.113.9"), "203.0.113.0/24");
        assert_eq!(net("64:ff9b::203.0.113.9"), "203.0.113.0/24");
        assert_eq!(net("64:ff9b:1::203.0.113.9"), "203.0.113.0/24");
        assert_eq!(ClientIp(None).network_key(), ClientIp(None).rate_key());
    }
}
