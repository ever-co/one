//! Which found things may be adopted and operated in place: one predicate that the platform's plan
//! and a node's alias map both apply (spec 080).
//!
//! A thing it refuses is never adopted (the plan lists it as refused, with the reason) and never
//! operated (a node drops its entry from the alias map, says why, and keeps the rest of the map in
//! force). What only a place can know (the container its agent runs in, a name its engine would
//! never give) stays with the place's provider ([`crate::InPlace::admit`]).

use crate::inventory::{Item, class};
use crate::kinds;

/// Why a found thing may not be adopted or operated in place.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    /// Ever One made it and manages it already (its ownership labels are on it).
    Managed,
    /// Its role is a part of the system (a cluster's own components, the platform's agents).
    PartOfTheSystem,
    /// A service the host itself cannot do without ([`protected_unit`]).
    Protected,
}

impl Refusal {
    /// The code on the wire (a plan's refusal `reason`).
    #[must_use]
    pub const fn code(self) -> &'static str {
        match self {
            Self::Managed => "managed_by_ever_one",
            Self::PartOfTheSystem => "part_of_the_system",
            Self::Protected => "protected",
        }
    }

    /// Why, in words a person reads as they are.
    #[must_use]
    pub const fn why(self) -> &'static str {
        match self {
            Self::Managed => "Ever One manages it",
            Self::PartOfTheSystem => "it is a part of the system",
            Self::Protected => PROTECTED,
        }
    }
}

/// What the predicate reads of a found thing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Candidate<'a> {
    /// The item's kind.
    pub kind: &'a str,
    /// Its own name at its place: its key without the `<kind>:` prefix.
    pub native: &'a str,
    /// Ever One's ownership labels are on it.
    pub managed: bool,
    /// The class of its role, when a refiner gave it one.
    pub class: Option<&'a str>,
}

impl<'a> Candidate<'a> {
    /// The candidate of the item `kind`, `key`, as the platform stores it.
    #[must_use]
    pub fn new(kind: &'a str, key: &'a str, managed: bool, class: Option<&'a str>) -> Self {
        Self {
            kind,
            native: native(kind, key),
            managed,
            class,
        }
    }

    /// The candidate of a found item.
    #[must_use]
    pub fn of(item: &'a Item) -> Self {
        Self::new(
            &item.kind,
            &item.key,
            item.managed,
            item.role.as_ref().map(|role| role.class.as_str()),
        )
    }
}

/// The object's own name at its place: `key` without its `<kind>:` prefix (a key of another kind
/// stays whole).
#[must_use]
pub fn native<'a>(kind: &str, key: &'a str) -> &'a str {
    key.strip_prefix(kind)
        .and_then(|rest| rest.strip_prefix(':'))
        .unwrap_or(key)
}

/// Why `candidate` may never be adopted nor operated in place; `None` when it may.
#[must_use]
pub fn refusal(candidate: &Candidate<'_>) -> Option<Refusal> {
    if candidate.managed {
        return Some(Refusal::Managed);
    }
    if candidate.class == Some(class::SYSTEM) {
        return Some(Refusal::PartOfTheSystem);
    }
    if candidate.kind == kinds::UNIT && protected_unit(candidate.native) {
        return Some(Refusal::Protected);
    }
    None
}

/// Why a part of the host itself is refused.
pub const PROTECTED: &str = "a part of the host itself (remote access, the firewall, networking, \
     the service manager, the container engine, scheduled jobs or Ever One's own agent): it is \
     never operated as adopted";

/// Services that are part of the host, by their whole name without `.service`.
const PROTECTED_NAMES: &[&str] = &[
    "debug-shell",
    "emergency",
    "rescue",
    "ssh",
    "sshd",
    "docker",
    "containerd",
    "podman",
    "nftables",
    "firewalld",
    "ufw",
    "networking",
    "cron",
    "crond",
    "sudo",
    "polkit",
    "auditd",
];

/// Services that are part of the host, by the start of their name.
const PROTECTED_PREFIXES: &[&str] = &[
    "systemd-",
    "dbus",
    "iptables",
    "ever-",
    "network",
    "NetworkManager",
];

/// Services that are part of the host, by a part of their name.
const PROTECTED_PARTS: &[&str] = &["getty"];

/// Whether the service `name` (`sshd.service`) is a part of the host itself that is never
/// adopted nor operated: remote access, consoles and rescue shells, the firewall, networking, the
/// service manager and its bus, the container engines, scheduled jobs, privilege tools, auditing
/// and Ever One's own agent. An instance of a template (`sshd@1-….service`) counts as its
/// template.
#[must_use]
pub fn protected_unit(name: &str) -> bool {
    let stem = name.strip_suffix(".service").unwrap_or(name);
    let template = stem.split('@').next().unwrap_or(stem);
    [stem, template].into_iter().any(|name| {
        PROTECTED_NAMES.contains(&name)
            || PROTECTED_PREFIXES
                .iter()
                .any(|prefix| name.starts_with(prefix))
            || PROTECTED_PARTS.iter().any(|part| name.contains(part))
    })
}

#[cfg(test)]
mod tests {
    use super::{Candidate, Refusal, native, protected_unit, refusal};
    use crate::inventory::{Item, Role};

    #[test]
    fn one_predicate_refuses_what_is_managed_part_of_the_system_or_the_host_itself() {
        let unit = |key: &'static str| Candidate::new("unit", key, false, None);
        assert_eq!(
            refusal(&unit("unit:sshd.service")),
            Some(Refusal::Protected)
        );
        assert_eq!(
            refusal(&unit("unit:getty@tty1.service")),
            Some(Refusal::Protected)
        );
        assert_eq!(
            refusal(&unit("unit:ever-agent.service")),
            Some(Refusal::Protected)
        );
        // A container named like a protected service is a person's container.
        assert_eq!(
            refusal(&Candidate::new("container", "container:sshd", false, None)),
            None
        );
        assert_eq!(
            refusal(&Candidate::new("container", "container:web", true, None)),
            Some(Refusal::Managed)
        );
        assert_eq!(
            refusal(&Candidate::new(
                "container",
                "container:kube-proxy",
                false,
                Some("system")
            )),
            Some(Refusal::PartOfTheSystem)
        );
        // Control: a person's service and a person's container pass.
        assert_eq!(refusal(&unit("unit:shop.service")), None);
        assert_eq!(
            refusal(&Candidate::new(
                "container",
                "container:shop",
                false,
                Some("web")
            )),
            None
        );
        // The codes and words a plan and a node say.
        assert_eq!(Refusal::Protected.code(), "protected");
        assert_eq!(Refusal::PartOfTheSystem.code(), "part_of_the_system");
        assert_eq!(Refusal::Managed.code(), "managed_by_ever_one");
        assert!(Refusal::Protected.why().contains("never operated"));
    }

    #[test]
    fn a_found_item_is_read_as_the_platform_stores_it() {
        let mut item = Item::new("unit", "sshd.service", "sshd");
        assert_eq!(Candidate::of(&item).native, "sshd.service");
        assert_eq!(refusal(&Candidate::of(&item)), Some(Refusal::Protected));
        item = Item::new("container", "kube-proxy", "kube-proxy");
        item.role = Some(Role {
            class: "system".into(),
            product: None,
            version: None,
            confidence: 90,
        });
        assert_eq!(
            refusal(&Candidate::of(&item)),
            Some(Refusal::PartOfTheSystem)
        );
        assert_eq!(native("unit", "unit:nginx.service"), "nginx.service");
        assert_eq!(native("unit", "container:x"), "container:x");
        assert!(protected_unit("systemd-journald.service"));
        assert!(!protected_unit("shop.service"));
    }
}
