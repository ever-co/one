//! How far a listening port is reachable: the exposure verdict (spec 080).
//!
//! A scan reports where a port listens (its bind address's [`scope`]). Whether anyone outside
//! can reach it also depends on the host's firewall and on the place itself. The verdict is
//! written as the `exposure` fact ([`ATTR`]) of a listener, and of a database, one of:
//!
//! - [`Exposure::Local`]: this machine only (a loopback address, or a container's own network);
//! - [`Exposure::Private`]: the local network only (a private address; in a cluster, a Service
//!   that is not published outside it);
//! - [`Exposure::Filtered`]: the host's firewall drops it for everyone;
//! - [`Exposure::Restricted`]: let in from some sources only (a firewall rule's sources, a load
//!   balancer's source ranges);
//! - [`Exposure::Unknown`]: it listens beyond the machine, and nothing checked whether a firewall
//!   lets it in;
//! - [`Exposure::Public`]: it listens beyond the machine and the host's firewall lets everyone in.
//!   A provider's firewall the platform cannot see may still block it.
//!
//! **Never under-report.** `port.public` is dropped only where the verdict proves the port
//! unreachable from outside ([`Exposure::unreachable`]); an `unknown` keeps it.
//!
//! **The firewall step is a seam.** [`FirewallReader`] is the host firewall's answer for one port,
//! from a snapshot of its rules. No reader is implemented yet: H30 (spec 051, the agent's
//! `firewall` module) fills it. Until then every bind beyond the machine is [`Exposure::Unknown`].
//!
//! **What tells.** A change of the `exposure` fact alone is recorded quiet while it does not
//! leave proof: the verdict appearing (an agent upgrade), narrowing, or going from `public` to
//! `unknown`. A verdict that leaves proof, from `local`, `private`, `filtered` or `restricted` to
//! `unknown` or `public`, is told as a change.

use std::net::IpAddr;

/// The fact that holds the verdict.
pub const ATTR: &str = "exposure";

/// The info note on an item whose verdict is [`Exposure::Unknown`] only because what decides it
/// could not be read (a cluster's Services, with the place's credential): it carries no
/// `port.public`, which is written where something is known to listen beyond the machine. The place
/// says why the read failed.
pub const UNREAD: &str = "exposure.unread";

/// How far a port is reachable, narrowest first: [`Ord`] puts the widest last.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Exposure {
    /// This machine only.
    Local,
    /// The local network only.
    Private,
    /// The host's firewall drops it for everyone.
    Filtered,
    /// Let in from some sources only.
    Restricted,
    /// Beyond the machine, and not checked.
    Unknown,
    /// Beyond the machine, and the host's firewall lets everyone in.
    Public,
}

impl Exposure {
    /// Every verdict, narrowest first.
    pub const ALL: [Self; 6] = [
        Self::Local,
        Self::Private,
        Self::Filtered,
        Self::Restricted,
        Self::Unknown,
        Self::Public,
    ];

    /// The verdict as the `exposure` fact writes it.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Local => "local",
            Self::Private => "private",
            Self::Filtered => "filtered",
            Self::Restricted => "restricted",
            Self::Unknown => "unknown",
            Self::Public => "public",
        }
    }

    /// The verdict `text` writes, if it writes one.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|e| e.as_str() == text)
    }

    /// Whether the verdict proves the port unreachable from outside the machine's network, so
    /// that `port.public` is not written: `local`, `private`, `filtered` or `restricted`. An
    /// `unknown` is not proof.
    #[must_use]
    pub const fn unreachable(self) -> bool {
        matches!(
            self,
            Self::Local | Self::Private | Self::Filtered | Self::Restricted
        )
    }
}

/// Whom the host's firewall lets reach a port from outside.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Admits {
    /// Nobody: every source is dropped or refused.
    Nobody,
    /// Some sources only: a rule names addresses or ranges, and none of them is every address.
    Some,
    /// Every source: a rule for any address (sources `0.0.0.0/0` or `::/0`, or none named), or
    /// no firewall in force. A rule open to every address is this, never [`Admits::Some`].
    Everyone,
}

/// The host firewall's answer for one port, read on the host. No implementation exists yet: H30
/// (spec 051, the agent's `firewall` module) fills it.
///
/// The reader answers from a snapshot of the rules taken once per scan. [`FirewallReader::admits`]
/// is called inside a refiner, which is pure: it never runs a command or reads a file.
pub trait FirewallReader: Send + Sync + std::fmt::Debug {
    /// Whom the firewall lets reach `port` over `proto` (`tcp`, `udp`) bound at `bind` from
    /// outside, or `None` when it cannot tell.
    ///
    /// - `bind` is the address the port is bound to. Its family says which rules apply (IPv4 or
    ///   IPv6), and a rule may name it as the destination. A wildcard of one family (`0.0.0.0`,
    ///   `::`) is every address of that family; an IPv6 wildcard may take IPv4 too, so its
    ///   answer is the widest of both families. `None` is every address of both families (a
    ///   merged `*` listener, a published port with no host address): the widest of both.
    /// - Where the rules depend on what the reader cannot match (an input interface, a
    ///   destination it cannot place), the answer is the widest they allow, or `None`.
    /// - A port the container engine publishes (`published`) is judged by the path its traffic
    ///   takes (the forward path and the engine's `DOCKER-USER` chain), not by the input chain a
    ///   host firewall's own policy covers.
    fn admits(
        &self,
        proto: &str,
        bind: Option<IpAddr>,
        port: u16,
        published: bool,
    ) -> Option<Admits>;
}

/// Who an address is reachable by: `loopback` (127.0.0.0/8, `::1`), `any` (a wildcard),
/// `private` (RFC 1918, the shared 100.64.0.0/10 range, IPv4 link-local, IPv6 unique-local and
/// link-local) or `public`. An IPv4-mapped IPv6 address (`::ffff:10.0.0.5`) is judged as the
/// IPv4 address it maps. A listener's `scope` fact.
#[must_use]
pub fn scope(address: IpAddr) -> &'static str {
    match address.to_canonical() {
        IpAddr::V4(v4) if v4.is_unspecified() => "any",
        IpAddr::V4(v4) if v4.is_loopback() => "loopback",
        IpAddr::V4(v4) => {
            let [a, b, ..] = v4.octets();
            let shared = a == 100 && (64..128).contains(&b);
            if v4.is_private() || v4.is_link_local() || shared {
                "private"
            } else {
                "public"
            }
        }
        IpAddr::V6(v6) if v6.is_unspecified() => "any",
        IpAddr::V6(v6) if v6.is_loopback() => "loopback",
        IpAddr::V6(v6) if v6.is_unique_local() || v6.is_unicast_link_local() => "private",
        IpAddr::V6(_) => "public",
    }
}

/// The [`scope`] of an address as a published port writes it: empty, `*`, `0.0.0.0` and `::`
/// are every address (`any`), and so is text that is no address (never under-report).
#[must_use]
pub fn scope_of_text(text: &str) -> &'static str {
    let text = text.trim().trim_start_matches('[').trim_end_matches(']');
    text.parse::<IpAddr>().map_or("any", scope)
}

/// The verdict for a port bound at `scope` (as [`scope`] writes it), given the host firewall's
/// answer when a reader gave one:
///
/// - `loopback` → [`Exposure::Local`]; `private` → [`Exposure::Private`];
/// - `any` or `public`: the firewall decides. No answer → [`Exposure::Unknown`]; nobody →
///   [`Exposure::Filtered`]; some sources → [`Exposure::Restricted`]; everyone →
///   [`Exposure::Public`];
/// - a scope it does not know → [`Exposure::Unknown`].
#[must_use]
pub fn verdict(scope: &str, firewall: Option<Admits>) -> Exposure {
    match scope {
        "loopback" => Exposure::Local,
        "private" => Exposure::Private,
        "any" | "public" => match firewall {
            None => Exposure::Unknown,
            Some(Admits::Nobody) => Exposure::Filtered,
            Some(Admits::Some) => Exposure::Restricted,
            Some(Admits::Everyone) => Exposure::Public,
        },
        _ => Exposure::Unknown,
    }
}

/// Where and how a port is bound, as [`judge`] asks about it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Bind<'a> {
    /// Its [`scope`].
    pub scope: &'a str,
    /// The address, `None` for every address of both families ([`FirewallReader::admits`]).
    pub address: Option<IpAddr>,
    /// `tcp` or `udp`.
    pub proto: &'a str,
    /// The port.
    pub port: u16,
    /// Whether the container engine publishes it.
    pub published: bool,
}

/// The verdict for a port bound as `bind` says, asking `reader` (when one is installed) only for
/// a bind beyond the machine.
#[must_use]
pub fn judge(bind: Bind<'_>, reader: Option<&dyn FirewallReader>) -> Exposure {
    let firewall = match bind.scope {
        "any" | "public" => {
            reader.and_then(|r| r.admits(bind.proto, bind.address, bind.port, bind.published))
        }
        _ => None,
    };
    verdict(bind.scope, firewall)
}

#[cfg(test)]
mod tests {
    use std::net::IpAddr;

    use super::{Admits, Bind, Exposure, FirewallReader, judge, scope, scope_of_text, verdict};

    /// The verdict table: one row per branch (bound address, then the firewall's answer).
    #[test]
    fn the_verdict_follows_the_bind_then_the_firewall() {
        let rows: [(&str, Option<Admits>, Exposure); 10] = [
            // The bind decides alone.
            ("loopback", None, Exposure::Local),
            ("loopback", Some(Admits::Everyone), Exposure::Local),
            ("private", None, Exposure::Private),
            ("private", Some(Admits::Everyone), Exposure::Private),
            // Beyond the machine with no reader: not checked, so not proven unreachable.
            ("any", None, Exposure::Unknown),
            ("public", None, Exposure::Unknown),
            // The firewall decides.
            ("any", Some(Admits::Nobody), Exposure::Filtered),
            ("any", Some(Admits::Some), Exposure::Restricted),
            ("public", Some(Admits::Everyone), Exposure::Public),
            // A scope nothing knows is not proof.
            ("elsewhere", Some(Admits::Nobody), Exposure::Unknown),
        ];
        for (scope, firewall, want) in rows {
            assert_eq!(verdict(scope, firewall), want, "{scope} {firewall:?}");
        }
    }

    /// `port.public` goes only where the verdict proves the port unreachable; `unknown` keeps it.
    #[test]
    fn only_a_proven_verdict_drops_port_public() {
        let unreachable: Vec<_> = Exposure::ALL
            .into_iter()
            .filter(|e| e.unreachable())
            .collect();
        assert_eq!(
            unreachable,
            [
                Exposure::Local,
                Exposure::Private,
                Exposure::Filtered,
                Exposure::Restricted
            ]
        );
        for e in Exposure::ALL {
            assert_eq!(Exposure::parse(e.as_str()), Some(e));
        }
        assert_eq!(Exposure::parse("internal"), None);
        assert!(Exposure::Public > Exposure::Unknown && Exposure::Unknown > Exposure::Restricted);
    }

    #[derive(Debug)]
    struct Drops;

    impl FirewallReader for Drops {
        fn admits(
            &self,
            _proto: &str,
            bind: Option<IpAddr>,
            _port: u16,
            _published: bool,
        ) -> Option<Admits> {
            // Drops IPv4 only: an IPv6 bind, or one of both families, is not proven filtered.
            match bind {
                Some(IpAddr::V4(_)) => Some(Admits::Nobody),
                _ => None,
            }
        }
    }

    /// The reader is asked only for a bind beyond the machine, with the bind's address (its
    /// family); without one, such a bind is `unknown`.
    #[test]
    fn the_reader_is_asked_for_a_bind_beyond_the_machine_only() {
        let bind = |scope, address: Option<&str>| Bind {
            scope,
            address: address.map(|a| a.parse::<IpAddr>().unwrap()),
            proto: "tcp",
            port: 5432,
            published: false,
        };
        assert_eq!(judge(bind("any", Some("0.0.0.0")), None), Exposure::Unknown);
        assert_eq!(
            judge(bind("any", Some("0.0.0.0")), Some(&Drops)),
            Exposure::Filtered
        );
        assert_eq!(
            judge(bind("any", Some("::")), Some(&Drops)),
            Exposure::Unknown,
            "the IPv6 rules are not the IPv4 ones"
        );
        assert_eq!(
            judge(bind("any", None), Some(&Drops)),
            Exposure::Unknown,
            "both families"
        );
        assert_eq!(
            judge(bind("loopback", Some("127.0.0.1")), Some(&Drops)),
            Exposure::Local
        );
    }

    #[test]
    fn scopes() {
        let ip = |text: &str| text.parse::<IpAddr>().unwrap();
        for (address, want) in [
            ("127.0.0.1", "loopback"),
            ("127.1.2.3", "loopback"),
            ("::1", "loopback"),
            ("0.0.0.0", "any"),
            ("::", "any"),
            ("10.1.2.3", "private"),
            ("172.16.0.1", "private"),
            ("192.168.1.10", "private"),
            ("169.254.1.1", "private"),
            ("100.100.1.1", "private"),
            // The shared range's edges: 100.64.0.0/10.
            ("100.63.255.255", "public"),
            ("100.64.0.0", "private"),
            ("100.127.255.255", "private"),
            ("100.128.0.0", "public"),
            ("fd00::1", "private"),
            ("fe80::1", "private"),
            ("8.8.8.8", "public"),
            ("172.32.0.1", "public"),
            ("2001:db8::1", "public"),
            // An IPv4-mapped address is the IPv4 address it maps.
            ("::ffff:127.0.0.1", "loopback"),
            ("::ffff:10.0.0.5", "private"),
            ("::ffff:100.64.0.1", "private"),
            ("::ffff:0.0.0.0", "any"),
            ("::ffff:203.0.113.9", "public"),
        ] {
            assert_eq!(scope(ip(address)), want, "{address}");
        }
        // As a published port writes it: a wildcard, nothing, or no address at all is any.
        for (text, want) in [
            ("", "any"),
            ("*", "any"),
            ("0.0.0.0", "any"),
            ("::", "any"),
            ("[::]", "any"),
            ("127.0.0.1", "loopback"),
            ("10.0.0.5", "private"),
            ("203.0.113.9", "public"),
            ("[::ffff:127.0.0.1]", "loopback"),
            ("::ffff:10.0.0.5", "private"),
            ("not an address", "any"),
        ] {
            assert_eq!(scope_of_text(text), want, "{text:?}");
        }
    }
}
