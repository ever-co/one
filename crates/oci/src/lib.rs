//! `ever-one-oci` — the OCI distribution API spoken with a registry grant, and an image registry
//! over it (spec 032 / H11 decisions 25–31): what the built-in registry's provider
//! (`registry-zot`) and the workspaces' registries' (`registry-oci`) share.
//!
//! - [`client`]: [`Client`] (one registry) and [`Session`] (that registry with one grant):
//!   manifests and indexes, tags, referrers, blobs (uploaded whole or streamed from another
//!   registry, following its redirects), deletes; a password grant answers the registry's `Bearer`
//!   challenge at its token service; an anonymous grant sends nothing; what a registry points at
//!   elsewhere is fetched only where the client's [`UrlCheck`](client::UrlCheck) admits; a
//!   refusal becomes the contract's [`RegistryError`](ever_one_image_registry_api::RegistryError)
//!   by its distribution error code, else its status;
//! - [`registry`]: [`Distribution`], an
//!   [`ImageRegistry`](ever_one_image_registry_api::ImageRegistry) over a client: resolve (with
//!   the platforms an index or a configuration names), tags in pages, delete, referrers,
//!   artifacts (signatures) pushed beside an image and read back, copies that keep the digest.
//!   How grants are minted is the provider's ([`Grants`]);
//! - [`scripted`]: [`Pusher`], the conformance suite's uploads over the same API.
//!
//! The caller builds the HTTP client: its certificate authorities and its outbound policy (the
//! hosts a plugin may reach) are the plugin's.

#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        reason = "assertions in tests are the point"
    )
)]

pub mod client;
pub mod registry;
pub mod scripted;

pub use client::{Client, Manifest, Session, Tags, UrlCheck};
pub use registry::{Distribution, Grants};
pub use scripted::Pusher;
