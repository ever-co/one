//! `ever-one-probe-roles` — the refiners that turn a list of found things into a picture
//! (spec 080 / H59 decisions 8, 11, 12).
//!
//! Probes report one family at a time. These refiners run after all of them, in this order:
//!
//! 0. [`same::SameCertificate`]: one item per certificate, whatever files it is in;
//! 1. [`links::Owners`]: each listening socket → the container that holds it;
//! 2. [`exposure::Exposures`]: each listener's exposure verdict (spec 080), from its bind address
//!    and, once one is installed, the host firewall's reader;
//! 3. [`links::Routes`]: each site → the listener, unit or container its upstreams reach, and
//!    back (`served_by`);
//! 4. [`classify::Roles`]: what each thing is for, from the [`signatures`] table;
//! 5. [`classify::Databases`]: a `database` item for every database and cache, whatever runs it;
//! 6. [`notes::Notes`]: what a person should read first.
//!
//! Facts these refiners read, by the names the probe crates emit: containers `id`, `image`,
//! `ports[{host_ip, host, container, proto}]`, `mounts[{source}]`, `restart`, `health`,
//! `compose.service`; units `program`, `origin`; listeners `port`, `proto`, `scope`,
//! `cgroup_container`, `process.comm`, `process.exe_deleted`; sites `proxy`, `upstreams`;
//! certificates `not_after`; processes `manager`, `program`, `interpreter`, `script`; stacks
//! `degraded`.
//!
//! Every refiner is pure (no file, no socket, no clock except the one [`notes::Notes`] is
//! built with, no firewall except the reader [`refiners_with`] is given) and idempotent: running
//! the set twice changes nothing.

#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        reason = "assertions in tests are the point"
    )
)]

pub mod classify;
pub mod exposure;
pub mod links;
pub mod notes;
pub mod same;
pub mod signatures;

use std::sync::Arc;

use ever_one_discovery_api::ProbeSet;

/// This crate's refiners, in the order they run, with no host firewall reader: a bind beyond the
/// machine is `unknown` (spec 080; H30 brings the reader).
#[must_use]
pub fn refiners() -> ProbeSet {
    refiners_with(exposure::Judge::default())
}

/// This crate's refiners, in the order they run, judging how far ports are reachable with
/// `judge`.
#[must_use]
pub fn refiners_with(judge: exposure::Judge) -> ProbeSet {
    ProbeSet::new()
        .refined_by(Arc::new(same::SameCertificate))
        .refined_by(Arc::new(links::Owners))
        .refined_by(Arc::new(exposure::Exposures::new(judge.clone())))
        .refined_by(Arc::new(links::Routes))
        .refined_by(Arc::new(classify::Roles))
        .refined_by(Arc::new(classify::Databases::new(judge.clone())))
        .refined_by(Arc::new(notes::Notes::new().judging(judge)))
}

#[cfg(test)]
mod tests {
    use super::refiners;

    #[test]
    fn the_set_runs_in_the_documented_order() {
        let ids: Vec<_> = refiners()
            .refiners()
            .iter()
            .map(|refiner| refiner.id())
            .collect();
        assert_eq!(
            ids,
            [
                "certificates.same",
                "owners",
                "exposure",
                "routes",
                "roles",
                "databases",
                "notes"
            ]
        );
        assert!(refiners().probes().is_empty());
    }
}
