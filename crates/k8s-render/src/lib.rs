//! `ever-one-k8s-render` — the one writer of Kubernetes objects in Ever One (spec 028 / H07
//! decision 2).
//!
//! Every render here is a **pure function**: a definition in, objects or files out, the same
//! bytes every time. Nothing in this crate reads a cluster, a database or the environment, so a
//! render can be committed as a fixture, diffed in review, previewed in the console and applied
//! by any mode (server-side apply, a `GitOps` pull request, an export) without the modes drifting
//! apart.
//!
//! - [`fleet_v1`] is spec 021's render, moved here unchanged: an app manifest (`ever-app.json`,
//!   schema version 1) and an environment → the files of the fleet's `GitOps` layout. Its input
//!   type is its own ([`fleet_v1::manifest::AppManifest`]), so nothing a later render adds can
//!   change what it writes; the committed Acme Shop fixture holds it to that.
//!
//! The render of a target-neutral workload (the `standard` profile, used by the Kubernetes
//! target adapter) joins this crate next to `fleet_v1`; it is not here yet.

#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        reason = "assertions in tests are the point"
    )
)]

pub mod fleet_v1;
pub mod layout;
pub mod names;
pub mod objects;
pub mod policy;
pub mod routes;
pub mod scaling;
pub mod standard;
pub mod tls;

#[cfg(test)]
mod reach_tests;
#[cfg(test)]
mod unlabelled;
