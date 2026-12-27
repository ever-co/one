//! `ever-one-discovery-api` — discovery and adoption in place (spec 080 / H59).
//!
//! Ever One starts from what already runs. A **scan** is a read-only look at a place (a server, a
//! Kubernetes cluster, an account at a provider) that answers with an [`Inventory`]: the
//! containers, stacks, services, sites, certificates, schedules and databases found there.
//! **Adopting** an item records it as a resource of the workspace without changing anything at
//! the place it runs: no restart, no relabel, no rewritten file.
//!
//! Everything here is a seam other crates plug into (constitution I):
//!
//! - [`inventory`]: the wire format of a scan, bounded and validated, with a stable key and a
//!   fingerprint per item so two scans can be compared;
//! - [`kinds`]: [`kinds::KindSpec`] and the [`kinds::ItemKinds`] slot plugins register their item
//!   kinds into;
//! - [`probe`]: the node agent's side. A [`probe::Probe`] reads one thing on a host; a
//!   [`probe::Refiner`] links and classifies what the probes found; a [`probe::ProbeSet`] is what
//!   a binary composes; a [`probe::Scanner`] is what the agent's `inventory.scan` command calls; a
//!   [`probe::Watch`] says when the host changed between scans;
//! - [`source`]: the platform's side. A [`source::DiscoverySource`] lists the places of one kind
//!   a workspace has and scans one; providers register into the [`source::Sources`] slot, and say
//!   that one of their places changed into the [`source::Changes`] slot;
//! - [`adopt`]: verbs an adopted item answers to, and the plan a person confirms; the node's
//!   side of acting on an adopted object in place: the [`adopt::AliasMap`] of objects a node may
//!   act on, the [`adopt::InPlace`] providers a binary composes into an [`adopt::InPlaceSet`],
//!   and the answers' shapes; the [`adopt::InPlaceOffer`] a place says it carries out now;
//! - [`exposure`]: how far a listening port is reachable (the verdict, and the host firewall
//!   reader seam H30 fills);
//! - [`admission`]: the one predicate of what may never be adopted nor operated in place, which
//!   the platform's plan and a node's alias map both apply;
//! - [`redact`]: what never leaves a host (values of variables, credentials in arguments).
//!
//! The contract grows additively: a new field has a default, a new kind is a registration, a new
//! probe is a crate.

#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        reason = "assertions in tests are the point"
    )
)]

pub mod admission;
pub mod adopt;
pub mod exposure;
pub mod inventory;
pub mod kinds;
pub mod page;
pub mod probe;
pub mod redact;
pub mod source;

pub use adopt::{
    ALIASES_COMMAND, ActAnswer, ActError, ActRequest, Action, AdoptionPlan, Alias, AliasError,
    AliasMap, Effect, IN_PLACE, InPlace, InPlaceOffer, InPlaceSet, LogsAnswer, MemberState,
    StatusAnswer, Verb,
};
pub use inventory::{
    Inventory, InventoryError, Item, Level, Link, Note, ProbeReport, ProbeStatus, Role, State,
};
pub use kinds::{ItemKinds, KindSpec};
pub use page::{PageRef, ScanPage};
pub use probe::{
    Feed, Host, NotWatched, Probe, ProbeSet, Refiner, ScanRequest, Scanner, Skip, Watch,
};
pub use source::{
    ChangeListener, Changes, DiscoverySource, PlaceChanged, PlaceOnline, RefusedAlias, SourceError,
    SourceRef, Sources, Synced,
};

/// The node command that runs a scan (the name is reserved for this spec in the node protocol's
/// catalogue). Its payload is a [`ScanRequest`]; its answer is a [`ScanPage`].
pub const SCAN_COMMAND: &str = "inventory.scan";

/// The event a node's agent sends when what runs on its host changed (spec 080): its [`Watch`] said
/// so (the container engine created, started, stopped or removed a container, a network or a
/// volume). It carries nothing: what changed is the scan's to find. One scans the server, at most
/// once per place in its rate window.
pub const CHANGED_EVENT: &str = "inventory.changed";
