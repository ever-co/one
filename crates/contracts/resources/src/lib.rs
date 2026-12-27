//! `ever-one-resources-api` — the resource model's contract (spec 022 / H01).
//!
//! The `resources` plugin owns environments, resources and releases; nothing depends on it.
//! Other plugins meet it here (constitution I):
//!
//! - [`kinds`]: [`kinds::KindRegistration`] and the [`kinds::ResourceKinds`] slot plugins register
//!   their resource kinds into (decisions 1–2, 23);
//! - [`schema`]: the fail-closed JSON Schema validator every kind (and the App manifest) uses;
//! - [`ids`]: `<prefix>_<ULID>` identifiers (decision 7a);
//! - [`labels`]: `key=value` labels and selectors (decision 26);
//! - [`model`]: environment kinds and names, resource names, placements, phases, conditions;
//! - [`window`]: [`window::MaintenanceWindow`] (decision 28);
//! - [`manifests`]: the [`manifests::ManifestFormats`] slot config-as-code formats register into
//!   (decision 19: `import` / `export`);
//! - [`slots`]: [`slots::Releases`], [`slots::Resources`], [`slots::Placement`] and
//!   [`slots::ObjectResolvers`] (decisions 7a, 24); [`slots::ResourceSpecs`] (a resource's spec
//!   for plugins that index part of it) and [`slots::SpecChecks`] (checks of a spec that need a
//!   plugin's state), both added by spec 029 / H08;
//! - [`source`]: the `source` block of the kinds that build (spec 029 / H08 decision 2);
//! - [`deploy`]: the `deploy` block of the kinds that deploy a release (spec 031 / H10).
//! - [`fleet`]: the [`fleet::FleetApps`] slot, spec 021's render of a registered app for a `GitOps`
//!   target with the `fleet-v1` layout (spec 028 / H07).
//!
//! The workload every kind compiles to is `ever_one_deploy_api::workload` (decision 12).

#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        reason = "assertions in tests are the point"
    )
)]

pub mod aggregate;
pub mod build;
pub mod deploy;
pub mod fleet;
pub mod ids;
pub mod kinds;
pub mod labels;
pub mod manifests;
pub mod model;
pub mod schema;
pub mod slots;
pub mod source;
pub mod window;

pub use kinds::{KindRegistration, ResourceKinds};
pub use manifests::ManifestFormats;
pub use slots::{
    ClusterNamespace, ClusterNamespaces, ObjectResolvers, Placement, PlacementChecks,
    PreviewShares, Releases, ResourcePlace, ResourceSpecs, Resources, SpecChecks, out_of_reach,
};
pub use window::MaintenanceWindow;
