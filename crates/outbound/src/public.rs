//! Public-only HTTP for URLs a customer hands us (a team's identity provider, spec 011 D11; the
//! webhooks guard of spec 007 T5): `https` only, never a private, loopback or link-local address
//! (checked when the name is resolved, so a rebound name has no gap), no redirects, no proxy, and
//! bounded time and size. The operator's `allow_private` admits private and loopback addresses,
//! never a link-local or cloud metadata one ([`is_barred`]); only an allow-list entry that lies
//! inside such a range admits it.
//!
//! An IPv4 address reached through a translation prefix is checked as that IPv4 address when the
//! prefix can be recognised from the address alone: v4-mapped, v4-compatible, NAT64's well-known
//! `64:ff9b::/96` form, 6to4 and Teredo. A network-specific NAT64 prefix (RFC 6052) cannot be: an
//! address under it looks like any global IPv6 address, so the IPv4 address it reaches is not
//! checked. An installation behind such a NAT64 must not rely on this module for that.
//!
//! Callers check the URL's shape with [`check_url`], build a client with [`client`], and read
//! answers with [`read_capped`]. People see only the coarse [`PublicError`] reasons; a fetched
//! body is never echoed back.

use std::fmt;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

/// Why a public-only call was refused, in words a person can act on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PublicError {
    /// Not an `https` URL (or `http` on a loopback installation), has credentials, no host, or
    /// is too long.
    BadUrl(&'static str),
    /// The name (or literal) is a reserved address.
    PrivateAddress,
    /// The name does not resolve, or nothing answered.
    Unreachable,
    /// It took longer than allowed.
    TimedOut,
    /// It answered with a redirect, which is never followed.
    Redirected,
    /// The answer is larger than allowed.
    TooLarge,
}

impl fmt::Display for PublicError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BadUrl(why) => f.write_str(why),
            Self::PrivateAddress => f.write_str("it resolves to a private address"),
            Self::Unreachable => f.write_str("it is unreachable"),
            Self::TimedOut => f.write_str("it timed out"),
            Self::Redirected => f.write_str("it answered with a redirect"),
            Self::TooLarge => f.write_str("its answer is too large"),
        }
    }
}

impl std::error::Error for PublicError {}

/// Whether `ip` is in a range a customer-supplied URL must never reach: RFC 1918, loopback,
/// link-local (and the metadata range in it), unspecified, broadcast, documentation, multicast,
/// `0/8`, CGNAT, `198.18/15`, `240/4`, IPv6 ULA and link-local, and the translation prefixes
/// (NAT64, 6to4, Teredo, v4-mapped, v4-compatible) that reach them.
#[must_use]
pub fn is_reserved(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let [a, b, ..] = v4.octets();
            v4.is_private()
                || v4.is_loopback()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_broadcast()
                || v4.is_documentation()
                || v4.is_multicast()
                || a == 0 // "this network", 0.0.0.0/8
                || a == 100 && (64..128).contains(&b) // carrier-grade NAT
                || a == 198 && (18..20).contains(&b) // benchmarking, 198.18.0.0/15
                || a >= 240 // reserved, 240.0.0.0/4
        }
        IpAddr::V6(v6) => {
            let s = v6.segments();
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || (s[0] & 0xfe00) == 0xfc00
                || (s[0] & 0xffc0) == 0xfe80
                // Translation prefixes reach IPv4 space: NAT64 (64:ff9b::/32, the well-known prefix
                // and RFC 8215's local-use one), 6to4 (2002::/16), Teredo (2001::/32) and the
                // deprecated IPv4-compatible addresses (::/96).
                || (s[0] == 0x64 && s[1] == 0xff9b)
                || s[0] == 0x2002
                || (s[0] == 0x2001 && s[1] == 0)
                || s[..6] == [0; 6]
                || v6
                    .to_ipv4_mapped()
                    .is_some_and(|v4| is_reserved(IpAddr::V4(v4)))
        }
    }
}

/// The ranges no customer URL reaches, whether or not the operator allows private addresses:
/// link-local, and the cloud metadata and platform addresses outside it that the providers
/// document. Only an allow-list entry that lies wholly inside one of them admits an address in it
/// ([`Cidr::within_barred`]).
const BARRED: [Cidr; 6] = [
    // IPv4 link-local (RFC 3927). The metadata services of AWS, Google Cloud, Azure and Oracle
    // Cloud answer at 169.254.169.254 in it.
    Cidr::v4([169, 254, 0, 0], 16),
    // Alibaba Cloud's ECS metadata service (in the shared address space, 100.64/10).
    Cidr::v4([100, 100, 100, 200], 32),
    // Azure's platform address: the host node's virtual IP, which the VM agent's WireServer and
    // the platform's DNS and DHCP answer on.
    Cidr::v4([168, 63, 129, 16], 32),
    // IPv6 link-local.
    Cidr::v6([0xfe80, 0, 0, 0, 0, 0, 0, 0], 10),
    // The range of AWS's IPv6 instance metadata service, fd00:ec2::254.
    Cidr::v6([0xfd00, 0x0ec2, 0, 0, 0, 0, 0, 0], 64),
    // Google Cloud's IPv6 metadata server (IPv6-only instances).
    Cidr::v6([0xfd20, 0x00ce, 0, 0, 0, 0, 0, 0x0254], 128),
];

/// The IPv4 addresses an IPv6 address carries: v4-mapped, v4-compatible (`::/96`), NAT64 in a
/// `/96` form under `64:ff9b::/32`, 6to4 (`2002::/16`), and Teredo (`2001::/32`: its server, and
/// its client, which is stored inverted). A network-specific NAT64 prefix cannot be recognised,
/// so the IPv4 address behind it is not found (the module's doc).
fn embedded_ipv4(v6: Ipv6Addr) -> [Option<Ipv4Addr>; 2] {
    let s = v6.segments();
    let v4 = |high: u16, low: u16| Some(Ipv4Addr::from(u32::from(high) << 16 | u32::from(low)));
    if let Some(mapped) = v6.to_ipv4_mapped() {
        [Some(mapped), None]
    } else if s[..6] == [0; 6] || (s[0] == 0x64 && s[1] == 0xff9b) {
        [v4(s[6], s[7]), None]
    } else if s[0] == 0x2002 {
        [v4(s[1], s[2]), None]
    } else if s[0] == 0x2001 && s[1] == 0 {
        [v4(s[2], s[3]), v4(!s[6], !s[7])]
    } else {
        [None, None]
    }
}

/// Whether `ip` is link-local or a cloud metadata or platform address ([`BARRED`]), directly or
/// as the IPv4 address a translation prefix carries.
fn is_link_local_or_metadata(ip: IpAddr) -> bool {
    let in_barred = |ip: IpAddr| BARRED.iter().any(|range| range.contains(ip));
    in_barred(ip)
        || match ip {
            IpAddr::V4(_) => false,
            IpAddr::V6(v6) => embedded_ipv4(v6)
                .into_iter()
                .flatten()
                .any(|v4| in_barred(IpAddr::V4(v4))),
        }
}

/// Whether a customer URL may not reach `ip`. A link-local or metadata address is refused unless an
/// allow-list entry in `ranges` lies inside its barred range (an operator's LAN range that happens
/// to hold one does not admit it). Any other reserved address is refused unless `allow_private`, or
/// an entry in `ranges` holds it.
fn barred(ip: IpAddr, allow_private: bool, ranges: &[Cidr]) -> bool {
    if is_link_local_or_metadata(ip) {
        return !ranges
            .iter()
            .any(|range| range.within_barred() && range.contains(ip));
    }
    !allow_private && is_reserved(ip) && !listed(ip, ranges)
}

/// Whether a customer-supplied address may never be reached: any reserved address, or with
/// `allow_private` a link-local or cloud metadata one. For callers that dial addresses themselves,
/// with no allow-list.
#[must_use]
pub fn is_barred(ip: IpAddr, allow_private: bool) -> bool {
    barred(ip, allow_private, &[])
}

/// An address range an operator lets customer URLs reach (`10.0.0.0/8`, `fd12:3456:789a::/48`,
/// or one address): a LAN server on a self-hosted installation (spec 038 / H17 decision 4). A
/// range admits a link-local or metadata address only when it lies inside that barred range
/// (`169.254.0.0/16`, `169.254.169.254`), never because it is wide enough to hold it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cidr {
    net: IpAddr,
    prefix: u8,
}

/// Every bit of an address `width` bits wide, as the low bits of a `u128`.
fn full(width: u32) -> u128 {
    if width == 128 {
        u128::MAX
    } else {
        (1u128 << width) - 1
    }
}

/// The bits of a `/prefix` mask of an address `width` bits wide.
fn mask(width: u32, prefix: u8) -> u128 {
    u128::MAX
        .checked_shl(width - u32::from(prefix))
        .unwrap_or(0)
        & full(width)
}

/// An address as a number and its width in bits (an IPv4-mapped IPv6 address as IPv4).
fn bits(ip: IpAddr) -> (u128, u32) {
    match ip {
        IpAddr::V4(v4) => (u128::from(u32::from(v4)), 32),
        IpAddr::V6(v6) => v6
            .to_ipv4_mapped()
            .map_or((u128::from(v6), 128), |v4| (u128::from(u32::from(v4)), 32)),
    }
}

impl Cidr {
    /// Whether `ip` is inside the range.
    #[must_use]
    pub fn contains(&self, ip: IpAddr) -> bool {
        let (net, width) = bits(self.net);
        let (ip, ip_width) = bits(ip);
        let m = mask(width, self.prefix);
        width == ip_width && net & m == ip & m
    }

    /// An IPv4 range (for [`BARRED`]).
    const fn v4(octets: [u8; 4], prefix: u8) -> Self {
        Self {
            net: IpAddr::V4(Ipv4Addr::new(octets[0], octets[1], octets[2], octets[3])),
            prefix,
        }
    }

    /// An IPv6 range (for [`BARRED`]).
    const fn v6(s: [u16; 8], prefix: u8) -> Self {
        Self {
            net: IpAddr::V6(Ipv6Addr::new(
                s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7],
            )),
            prefix,
        }
    }

    /// Whether the whole range lies inside one [`BARRED`] range: the operator named a
    /// link-local or metadata range on purpose.
    fn within_barred(&self) -> bool {
        BARRED
            .iter()
            .any(|barred| self.prefix >= barred.prefix && barred.contains(self.net))
    }
}

impl std::str::FromStr for Cidr {
    type Err = String;

    /// `addr/prefix`, or one address. Host bits must be zero, and the range must not be wider
    /// than a `/8` (IPv4) or a `/7` (IPv6, the unique-local range): an allow-list names LAN ranges,
    /// not the internet.
    fn from_str(raw: &str) -> Result<Self, String> {
        let raw = raw.trim();
        let bad = || format!("`{raw}` is not an address range such as 10.0.0.0/8");
        let (addr, prefix) = raw.split_once('/').unwrap_or((raw, ""));
        let net: IpAddr = addr.parse().map_err(|_| bad())?;
        let (number, width) = bits(net);
        if width == 32 && net.is_ipv6() {
            return Err(format!("`{raw}`: write an IPv4 range as IPv4"));
        }
        let (min, max) = if width == 32 { (8, 32) } else { (7, 128) };
        let prefix: u8 = if prefix.is_empty() {
            max
        } else {
            prefix.parse().map_err(|_| bad())?
        };
        if prefix > max || prefix < min {
            return Err(format!("`{raw}` must be between /{min} and /{max}"));
        }
        if number & !mask(width, prefix) & full(width) != 0 {
            return Err(format!("`{raw}` has host bits set"));
        }
        Ok(Self { net, prefix })
    }
}

impl fmt::Display for Cidr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.net, self.prefix)
    }
}

fn listed(ip: IpAddr, ranges: &[Cidr]) -> bool {
    ranges.iter().any(|r| r.contains(ip))
}

/// Checks a URL's shape: `https` (or `http` to a local host on a `loopback` installation), no
/// user info or fragment, a host, and at most 2,048 bytes. An IP literal must not be reserved
/// unless `allow_private`, and even then not link-local or a metadata address.
///
/// # Errors
/// [`PublicError::BadUrl`] or [`PublicError::PrivateAddress`].
pub fn check_url(raw: &str, loopback: bool, allow_private: bool) -> Result<url::Url, PublicError> {
    check(raw, loopback, allow_private, &[])
}

/// [`check_url`] with an operator's allow-list: an IP literal inside `ranges` passes, and may be
/// reached over plain `http` (a LAN server without a public certificate). A name is checked when
/// it resolves ([`client_allowing`]), so it still needs `https`.
///
/// # Errors
/// [`PublicError::BadUrl`] or [`PublicError::PrivateAddress`].
pub fn check_url_allowing(
    raw: &str,
    loopback: bool,
    ranges: &[Cidr],
) -> Result<url::Url, PublicError> {
    check(raw, loopback, false, ranges)
}

fn check(
    raw: &str,
    loopback: bool,
    allow_private: bool,
    ranges: &[Cidr],
) -> Result<url::Url, PublicError> {
    if raw.len() > 2048 {
        return Err(PublicError::BadUrl("the URL is too long"));
    }
    let url = url::Url::parse(raw).map_err(|_| PublicError::BadUrl("that is not a URL"))?;
    let local = matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"));
    let on_list = match url.host() {
        Some(url::Host::Ipv4(ip)) => listed(IpAddr::V4(ip), ranges),
        Some(url::Host::Ipv6(ip)) => listed(IpAddr::V6(ip), ranges),
        _ => false,
    };
    match url.scheme() {
        "https" => {}
        "http" if loopback && local || on_list => {}
        _ => return Err(PublicError::BadUrl("it must be an https URL")),
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(PublicError::BadUrl("credentials do not belong in the URL"));
    }
    if url.fragment().is_some() {
        return Err(PublicError::BadUrl("the URL must not have a fragment"));
    }
    let literal = match url.host() {
        None => return Err(PublicError::BadUrl("the URL has no host")),
        Some(url::Host::Ipv4(ip)) => Some(IpAddr::V4(ip)),
        Some(url::Host::Ipv6(ip)) => Some(IpAddr::V6(ip)),
        Some(url::Host::Domain(_)) => None,
    };
    if let Some(ip) = literal
        && barred(ip, allow_private, ranges)
        && !(loopback && local)
    {
        return Err(PublicError::PrivateAddress);
    }
    Ok(url)
}

/// Resolves names and refuses an answer with any reserved address outside the operator's
/// allow-list (with `allow_private`, any link-local or metadata address outside it). The
/// connection goes only to the addresses checked here, so a second lookup cannot be rebound.
struct PublicResolver {
    ranges: Arc<[Cidr]>,
    allow_private: bool,
}

impl reqwest::dns::Resolve for PublicResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let host = name.as_str().to_owned();
        let ranges = self.ranges.clone();
        let allow_private = self.allow_private;
        Box::pin(async move {
            let addrs = lookup(&host).await?;
            if addrs.is_empty() {
                return Err(Box::new(PublicError::Unreachable) as Box<_>);
            }
            if addrs.iter().any(|a| barred(a.ip(), allow_private, &ranges)) {
                return Err(Box::new(PublicError::PrivateAddress) as Box<_>);
            }
            Ok(Box::new(addrs.into_iter()) as reqwest::dns::Addrs)
        })
    }
}

/// The addresses `host` answers, from the system's resolver. This module's tests answer the names
/// they choose themselves ([`tests::answer`]), so they can see what a client does with a name that
/// answers a metadata address.
async fn lookup(host: &str) -> std::io::Result<Vec<SocketAddr>> {
    #[cfg(test)]
    if let Some(addrs) = tests::answer(host) {
        return Ok(addrs);
    }
    Ok(tokio::net::lookup_host((host, 0)).await?.collect())
}

/// A client for customer-supplied URLs: names resolve only to public addresses (unless
/// `allow_private`, the operator's escape for an on-premises identity provider, which still never
/// reaches a link-local or metadata address), no redirect is followed, no proxy is used (a proxy
/// would resolve the name again, around the check), connecting takes at most 3 s and the whole
/// call at most `timeout`.
///
/// # Errors
/// When the TLS backend cannot be set up.
pub fn client(allow_private: bool, timeout: Duration) -> Result<reqwest::Client, reqwest::Error> {
    builder(allow_private, timeout).build()
}

/// [`client`]'s builder with every rule already set, for a caller that needs one setting more
/// (the TLS details of the answer, for a certificate check). Whatever it adds, it must not add a
/// proxy, a redirect policy or a resolver: those are the rules. The checking resolver is
/// installed with `allow_private` too, since it is what refuses a name answering a link-local or
/// metadata address.
pub fn builder(allow_private: bool, timeout: Duration) -> reqwest::ClientBuilder {
    let builder = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .connect_timeout(Duration::from_secs(3).min(timeout))
        .timeout(timeout);
    builder.dns_resolver(Arc::new(PublicResolver {
        ranges: Arc::from([]),
        allow_private,
    }))
}

/// [`client`] whose resolver also admits addresses inside `ranges` (the operator's allow-list); an
/// answer with any other reserved address is still refused, and an IP literal is checked by
/// [`check_url_allowing`] first.
///
/// # Errors
/// When the TLS backend cannot be set up.
pub fn client_allowing(
    ranges: &[Cidr],
    timeout: Duration,
) -> Result<reqwest::Client, reqwest::Error> {
    builder(true, timeout)
        .dns_resolver(Arc::new(PublicResolver {
            ranges: Arc::from(ranges),
            allow_private: false,
        }))
        .build()
}

/// The addresses of a customer-supplied server that a caller dials itself (a team's own SMTP
/// server, spec 038 / H17 §3.2 item 7), at `port`: an IP literal as it is, a name as it resolves
/// now. Refused when any of them is a reserved address outside the operator's `ranges`, as
/// [`client_allowing`] refuses one, unless the installation answers on loopback (`loopback`) and
/// the host is `localhost` or a loopback literal. The caller connects to these addresses, never
/// to the name again, so a second lookup cannot be rebound.
///
/// # Errors
/// [`PublicError::PrivateAddress`], or [`PublicError::Unreachable`] when the name does not
/// resolve.
pub async fn resolve_allowing(
    host: &str,
    port: u16,
    loopback: bool,
    ranges: &[Cidr],
) -> Result<Vec<SocketAddr>, PublicError> {
    let bare = host
        .strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(host);
    let addrs: Vec<SocketAddr> = match bare.parse::<IpAddr>() {
        Ok(ip) => vec![SocketAddr::new(ip, port)],
        Err(_) => lookup(bare)
            .await
            .map_err(|_| PublicError::Unreachable)?
            .into_iter()
            .map(|a| SocketAddr::new(a.ip(), port))
            .collect(),
    };
    if addrs.is_empty() {
        return Err(PublicError::Unreachable);
    }
    let local = bare == "localhost" || bare.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback());
    if loopback && local {
        return Ok(addrs);
    }
    if addrs.iter().any(|a| barred(a.ip(), false, ranges)) {
        return Err(PublicError::PrivateAddress);
    }
    Ok(addrs)
}

/// The coarse reason for a failed request.
#[must_use]
pub fn reason(error: &reqwest::Error) -> PublicError {
    if error.is_timeout() {
        return PublicError::TimedOut;
    }
    let mut source: Option<&(dyn std::error::Error + 'static)> = Some(error);
    while let Some(e) = source {
        if let Some(public) = e.downcast_ref::<PublicError>() {
            return public.clone();
        }
        source = e.source();
    }
    PublicError::Unreachable
}

/// Reads at most `max` bytes of an answer; a redirect or anything larger is refused.
///
/// # Errors
/// [`PublicError::Redirected`], [`PublicError::TooLarge`], or the transfer's reason.
pub async fn read_capped(
    mut response: reqwest::Response,
    max: usize,
) -> Result<Vec<u8>, PublicError> {
    if response.status().is_redirection() {
        return Err(PublicError::Redirected);
    }
    if response
        .content_length()
        .is_some_and(|n| n > u64::try_from(max).unwrap_or(u64::MAX))
    {
        return Err(PublicError::TooLarge);
    }
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|e| reason(&e))? {
        if body.len() + chunk.len() > max {
            return Err(PublicError::TooLarge);
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "a failed unwrap IS the test failing")]
mod tests {
    use std::net::{IpAddr, SocketAddr};
    use std::time::Duration;

    use super::{
        Cidr, PublicError, barred, builder, check_url, check_url_allowing, client, client_allowing,
        is_barred, is_link_local_or_metadata, is_reserved, read_capped, reason, resolve_allowing,
    };

    /// The resolver's fixed answers in these tests: names under `lookup.test`, which no real
    /// resolver answers, each with one address.
    pub(super) fn answer(host: &str) -> Option<Vec<SocketAddr>> {
        let ip = match host {
            "metadata-v4.lookup.test" => "169.254.169.254",
            "metadata-v6.lookup.test" => "fd00:ec2::254",
            "metadata-gcp.lookup.test" => "fd20:ce::254",
            "metadata-alibaba.lookup.test" => "100.100.100.200",
            "loopback.lookup.test" => "127.0.0.1",
            _ => return None,
        };
        Some(vec![SocketAddr::new(ip.parse().ok()?, 0)])
    }

    #[tokio::test]
    async fn a_server_dialled_directly_is_resolved_then_checked() {
        let ranges: Vec<Cidr> = vec!["10.0.0.0/8".parse().unwrap()];
        let public = resolve_allowing("93.184.215.14", 465, false, &[])
            .await
            .unwrap();
        assert_eq!(public, vec!["93.184.215.14:465".parse().unwrap()]);
        assert_eq!(
            resolve_allowing("10.0.0.5", 25, false, &[]).await,
            Err(PublicError::PrivateAddress)
        );
        assert!(
            resolve_allowing("10.0.0.5", 25, false, &ranges)
                .await
                .is_ok()
        );
        // A wide range never admits the metadata address, by literal or by name.
        for host in ["169.254.169.254", "metadata-v4.lookup.test"] {
            assert_eq!(
                resolve_allowing(host, 25, false, &ranges).await,
                Err(PublicError::PrivateAddress),
                "{host}"
            );
        }
        // Loopback: only on an installation that answers there, and only by its own names.
        assert_eq!(
            resolve_allowing("127.0.0.1", 2525, false, &[]).await,
            Err(PublicError::PrivateAddress)
        );
        for host in ["127.0.0.1", "[::1]"] {
            assert!(
                resolve_allowing(host, 2525, true, &[]).await.is_ok(),
                "{host}"
            );
        }
        assert_eq!(
            resolve_allowing("loopback.lookup.test", 2525, true, &[]).await,
            Err(PublicError::PrivateAddress),
            "a name that answers loopback is not the installation's own"
        );
    }

    #[test]
    fn reserved_ranges_are_refused() {
        for ip in [
            "10.0.0.1",
            "172.16.0.1",
            "192.168.1.1",
            "127.0.0.1",
            "169.254.169.254",
            "0.1.2.3",
            "100.64.0.1",
            "198.18.0.1",
            "240.0.0.1",
            "224.0.0.1",
            "::1",
            "fc00::1",
            "fe80::1",
            "64:ff9b::a00:1",
            "2002:a00:1::",
            "::ffff:10.0.0.1",
            // IPv4-compatible (::/96) and Teredo (2001::/32).
            "::7f00:1",
            "::a9fe:a9fe",
            "2001::1",
            "2001:0:a9fe:a9fe::",
        ] {
            assert!(is_reserved(ip.parse::<IpAddr>().unwrap()), "{ip}");
        }
        assert_eq!(
            check_url("https://[::7f00:1]/", false, false),
            Err(PublicError::PrivateAddress)
        );
        // Control: a public range next to Teredo's (2001:4860::/32) is not Teredo.
        assert!(!is_reserved(
            "2001:4860:4860::8888".parse::<IpAddr>().unwrap()
        ));
        for ip in ["1.1.1.1", "8.8.8.8", "2606:4700:4700::1111"] {
            assert!(!is_reserved(ip.parse::<IpAddr>().unwrap()), "{ip}");
        }
    }

    #[test]
    fn http_only_on_loopback_installations() {
        assert!(check_url("https://idp.example.com/", false, false).is_ok());
        assert_eq!(
            check_url("http://idp.example.com/", false, false),
            Err(PublicError::BadUrl("it must be an https URL"))
        );
        assert!(check_url("http://localhost:9/", true, false).is_ok());
        assert!(check_url("http://idp.example.com/", true, false).is_err());
        assert!(check_url("https://user:pw@idp.example.com/", false, false).is_err());
        assert!(check_url("https://idp.example.com/#x", false, false).is_err());
        assert!(
            check_url(
                &format!("https://idp.example.com/{}", "a".repeat(2048)),
                false,
                false
            )
            .is_err()
        );
    }

    #[test]
    fn ranges_parse_and_contain() {
        let lan: Cidr = "10.0.0.0/8".parse().unwrap();
        assert!(lan.contains("10.20.30.40".parse().unwrap()));
        assert!(lan.contains("::ffff:10.1.2.3".parse().unwrap()));
        assert!(!lan.contains("11.0.0.1".parse().unwrap()));
        let one: Cidr = "192.168.1.5".parse().unwrap();
        assert_eq!(one.to_string(), "192.168.1.5/32");
        assert!(one.contains("192.168.1.5".parse().unwrap()));
        assert!(!one.contains("192.168.1.6".parse().unwrap()));
        let ula: Cidr = "fc00::/7".parse().unwrap();
        assert!(ula.contains("fd12::1".parse().unwrap()));
        assert!(!ula.contains("2001:db8::1".parse().unwrap()));
        for bad in [
            "10.0.0.1/8",
            "0.0.0.0/0",
            "10.0.0.0/33",
            "::/0",
            "lan",
            "10.0.0.0/x",
        ] {
            assert!(bad.parse::<Cidr>().is_err(), "{bad}");
        }
    }

    #[test]
    fn an_allow_listed_literal_passes_and_nothing_else_does() {
        let ranges: Vec<Cidr> = vec!["10.1.0.0/16".parse().unwrap()];
        assert!(check_url_allowing("http://10.1.2.3:8065/hooks/x", false, &ranges).is_ok());
        assert!(check_url_allowing("https://10.1.2.3/hooks/x", false, &ranges).is_ok());
        assert_eq!(
            check_url_allowing("https://10.2.0.1/hooks/x", false, &ranges).err(),
            Some(PublicError::PrivateAddress)
        );
        assert!(check_url_allowing("http://chat.example.test/x", false, &ranges).is_err());
        assert!(check_url_allowing("https://127.0.0.1/x", false, &ranges).is_err());
        assert!(check_url_allowing("https://chat.example.test/x", false, &[]).is_ok());
    }

    #[tokio::test]
    async fn a_name_on_the_allow_list_resolves_and_others_do_not() {
        let listed: Vec<Cidr> = vec!["127.0.0.0/8".parse().unwrap(), "::1".parse().unwrap()];
        let lan = client_allowing(&listed, Duration::from_mins(1)).unwrap();
        let port = serve_once("HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\nok").await;
        let ok = lan
            .get(format!("http://localhost:{port}/"))
            .send()
            .await
            .unwrap();
        assert_eq!(ok.status(), 200);
        let other: Vec<Cidr> = vec!["10.0.0.0/8".parse().unwrap()];
        let closed = client_allowing(&other, Duration::from_mins(1)).unwrap();
        let err = closed.get("http://localhost:9/").send().await.unwrap_err();
        assert_eq!(reason(&err), PublicError::PrivateAddress);
    }

    #[test]
    fn an_ip_literal_is_checked_before_connecting() {
        assert_eq!(
            check_url("https://127.0.0.1/", false, false),
            Err(PublicError::PrivateAddress)
        );
        assert_eq!(
            check_url("https://[::1]/", false, false),
            Err(PublicError::PrivateAddress)
        );
        assert!(check_url("https://127.0.0.1/", false, true).is_ok());
        assert!(check_url("https://1.1.1.1/", false, false).is_ok());
    }

    /// The operator's `allow_private` admits private and loopback addresses, never a link-local or
    /// metadata one, whether a literal or a name's answer (the resolver's rule, `barred`), and
    /// however it is written (v4-mapped, v4-compatible, NAT64, 6to4, Teredo's server or client).
    /// The metadata and platform addresses other providers document too. Only an allow-list that
    /// names one admits it. Controls: a private literal and the public internet pass with
    /// `allow_private`; without it, link-local is refused as every reserved range is.
    #[test]
    fn allow_private_never_reaches_link_local_or_metadata_addresses() {
        let metadata = [
            "169.254.169.254",
            "169.254.0.1",
            "fe80::1",
            "fd00:ec2::254",
            "fd20:ce::254",
            "100.100.100.200",
            "168.63.129.16",
            "::ffff:169.254.169.254",
            "::a9fe:a9fe",
            "64:ff9b::a9fe:a9fe",
            "2002:a9fe:a9fe::",
            // Teredo: the server, then the client (stored inverted: !0x5601 is 0xa9fe).
            "2001:0:a9fe:a9fe::",
            "2001:0:102:304::5601:5601",
        ];
        for ip in metadata {
            let ip: std::net::IpAddr = ip.parse().unwrap();
            let url = match ip {
                std::net::IpAddr::V4(v4) => format!("https://{v4}/"),
                std::net::IpAddr::V6(v6) => format!("https://[{v6}]/"),
            };
            assert_eq!(
                check_url(&url, false, true),
                Err(PublicError::PrivateAddress),
                "{url}, allow_private"
            );
            assert_eq!(
                check_url(&url, true, true),
                Err(PublicError::PrivateAddress),
                "{url}, loopback and allow_private"
            );
            assert!(
                barred(ip, true, &[]),
                "a name answering {ip}, allow_private"
            );
            assert!(barred(ip, false, &[]), "a name answering {ip}");
            assert!(is_link_local_or_metadata(ip), "{ip}");
            assert!(is_barred(ip, true), "{ip}, a caller dialling it");
        }
        let listed: Vec<Cidr> = vec!["169.254.0.0/16".parse().unwrap()];
        assert!(check_url_allowing("https://169.254.169.254/", false, &listed).is_ok());
        assert!(!barred("169.254.169.254".parse().unwrap(), false, &listed));

        for ip in [
            "10.0.0.5",
            "fd12::1",
            "127.0.0.1",
            "1.1.1.1",
            "fd00:ec2:0:1::1",
            "fd20:ce::253",
            "100.100.100.201",
            "2001:0:102:304::fefe:fefe",
        ] {
            let ip: std::net::IpAddr = ip.parse().unwrap();
            assert!(!is_link_local_or_metadata(ip), "{ip}");
            assert!(!barred(ip, true, &[]), "{ip}, allow_private");
            assert!(!is_barred(ip, true), "{ip}, a caller dialling it");
        }
        assert!(check_url("https://10.0.0.5:8200/", false, true).is_ok());
        assert!(check_url("https://[fd12::1]/", false, true).is_ok());
        assert!(barred("10.0.0.5".parse().unwrap(), false, &[]));
    }

    /// With `allow_private` the client resolves names through the guard, and a private name still
    /// resolves (control: an on-premises server stays reachable).
    #[tokio::test]
    async fn allow_private_still_resolves_a_private_name() {
        let port = serve_once("HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\nok").await;
        let http = client(true, Duration::from_mins(1)).unwrap();
        let ok = http
            .get(format!("http://localhost:{port}/"))
            .send()
            .await
            .unwrap();
        assert_eq!(ok.status(), 200);
    }

    /// With `allow_private`, a host name that answers a metadata address is refused when it
    /// resolves, by [`builder`]'s client (the one a certificate check extends) and by [`client`].
    /// The names and their answers are this module's ([`answer`]), so no real metadata service is
    /// involved. Control: a name answering loopback is reached by both.
    #[tokio::test]
    async fn allow_private_refuses_a_name_answering_a_metadata_address() {
        let built = builder(true, Duration::from_mins(1)).build().unwrap();
        let plain = client(true, Duration::from_mins(1)).unwrap();
        for (which, http) in [("builder", &built), ("client", &plain)] {
            for host in [
                "metadata-v4.lookup.test",
                "metadata-v6.lookup.test",
                "metadata-gcp.lookup.test",
                "metadata-alibaba.lookup.test",
            ] {
                let error = http
                    .get(format!("http://{host}/latest/meta-data/"))
                    .send()
                    .await
                    .unwrap_err();
                assert_eq!(
                    reason(&error),
                    PublicError::PrivateAddress,
                    "{which}, {host}"
                );
            }
            let port = serve_once("HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\nok").await;
            let ok = http
                .get(format!("http://loopback.lookup.test:{port}/"))
                .send()
                .await
                .unwrap();
            assert_eq!(ok.status(), 200, "{which}");
        }
    }

    /// An allow-list entry admits a link-local or metadata address only when the entry lies wholly
    /// inside the barred range that holds it, so it names that range; an entry merely wide enough
    /// to hold it (all unique-local space, a /8 around link-local) does not. Controls: the wide
    /// entries still admit the private addresses they name, and the narrow ones admit the metadata
    /// address, as a literal and as a name's answer.
    #[test]
    fn only_an_entry_inside_a_barred_range_admits_a_metadata_address() {
        let wide: Vec<Cidr> = ["fd00::/8", "fc00::/7", "169.0.0.0/8"]
            .iter()
            .map(|entry| entry.parse().unwrap())
            .collect();
        for (url, ip) in [
            ("https://[fd00:ec2::254]/", "fd00:ec2::254"),
            ("https://169.254.169.254/", "169.254.169.254"),
        ] {
            assert_eq!(
                check_url_allowing(url, false, &wide).err(),
                Some(PublicError::PrivateAddress),
                "{url}"
            );
            assert!(barred(ip.parse().unwrap(), false, &wide), "{ip}");
        }
        assert!(check_url_allowing("https://[fd12::1]/", false, &wide).is_ok());
        assert!(!barred("fd00:1::1".parse().unwrap(), false, &wide));

        for (entry, url, ip) in [
            (
                "169.254.0.0/16",
                "https://169.254.169.254/",
                "169.254.169.254",
            ),
            (
                "169.254.169.254/32",
                "https://169.254.169.254/",
                "169.254.169.254",
            ),
            (
                "169.254.169.254",
                "https://169.254.169.254/",
                "169.254.169.254",
            ),
            ("fd00:ec2::/64", "https://[fd00:ec2::254]/", "fd00:ec2::254"),
        ] {
            let narrow: Vec<Cidr> = vec![entry.parse().unwrap()];
            assert!(check_url_allowing(url, false, &narrow).is_ok(), "{entry}");
            assert!(!barred(ip.parse().unwrap(), false, &narrow), "{entry}");
        }
    }

    #[tokio::test]
    async fn a_name_that_resolves_to_loopback_is_refused() {
        let http = client(false, Duration::from_mins(1)).unwrap();
        let error = http.get("http://localhost:9/").send().await.unwrap_err();
        assert_eq!(reason(&error), PublicError::PrivateAddress);
    }

    /// A one-shot HTTP server on loopback answering `answer` verbatim.
    async fn serve_once(answer: &'static str) -> u16 {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            if let Ok((mut socket, _)) = listener.accept().await {
                let mut buf = [0_u8; 1024];
                let _ = socket.read(&mut buf).await;
                let _ = socket.write_all(answer.as_bytes()).await;
            }
        });
        port
    }

    #[tokio::test]
    async fn redirects_are_never_followed() {
        let port = serve_once(
            "HTTP/1.1 302 Found\r\nLocation: http://169.254.169.254/\r\nContent-Length: 0\r\n\r\n",
        )
        .await;
        // Loopback is reserved, so the test server needs the operator's escape.
        let http = client(true, Duration::from_mins(1)).unwrap();
        let response = http
            .get(format!("http://127.0.0.1:{port}/"))
            .send()
            .await
            .unwrap();
        assert_eq!(
            read_capped(response, 1024).await,
            Err(PublicError::Redirected)
        );
    }

    #[tokio::test]
    async fn answers_over_the_cap_are_refused() {
        let port =
            serve_once("HTTP/1.1 200 OK\r\nContent-Length: 2000\r\nConnection: close\r\n\r\n")
                .await;
        let http = client(true, Duration::from_mins(1)).unwrap();
        let response = http
            .get(format!("http://127.0.0.1:{port}/"))
            .send()
            .await
            .unwrap();
        assert_eq!(
            read_capped(response, 1024).await,
            Err(PublicError::TooLarge)
        );
    }
}
