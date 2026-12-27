//! `ever-one-probe-engine` — discovery probes for a container engine (spec 080 / H59):
//! containers, volumes and networks through the engine's API socket, Compose stacks and
//! label-declared routes.
//!
//! Everything here **only reads**: the probe sends `GET`s to the engine's Unix socket (the Docker
//! Engine API, which Podman's service speaks too) and nothing else. Values of environment
//! variables never leave the host; command lines and label values lose their credentials (see
//! [`ever_one_discovery_api::redact`]).
//!
//! [`probes`] is the set a node agent composes: the [`EngineProbe`] (id `engine`), refined by
//! [`Stacks`] (id `stacks`) then [`LabelRoutes`] (id `routes.labels`). [`EngineEvents`] is the
//! engine's event stream, which says when what the probe reports changed (spec 080): a container,
//! network or volume that came, went or changed state ([`CHANGES`]). The platform's own build
//! containers (label `ever.build`, [`BUILD_LABEL`]) are its machinery: the probe leaves them out,
//! and their events (and their joining or leaving a network) are no change.
//!
//! # What it reports
//!
//! Other crates rely on these names; they only grow.
//!
//! **`container`** (key `container:<name>`, by `engine`). State: `running` runs; `exited`,
//! `created`, `paused` are stopped; `restarting`, `dead` failed; else unknown. `managed` when the
//! label `ever.managed` is `true`. A container with the label `ever.build` is left out. Attrs,
//! each left out when empty:
//! - `id` (the full id), `image` (the reference it was started from), `image_id` (`sha256:…`),
//!   `created` (RFC 3339, as the engine gives it), `restart` (the restart policy, `no` when none);
//! - `ports`: published ports, sorted, without repeats, `[{ host_ip, host, container, proto }]`;
//! - `exposed`: `["8080/tcp"]`;
//! - `env`: `[{ name, secret }]`, names only, at most 200;
//! - `mounts`: `[{ type, source, target, rw }]`, `type` `volume`, `bind` or `tmpfs`, `source` the
//!   volume's name or the host path;
//! - `networks`: sorted names;
//! - `command`: entrypoint and arguments, redacted, at most 500 characters;
//! - `user`; `health` (`healthy`, `unhealthy` or `starting`, only with a health check);
//! - `compose`: `{ project, service, working_dir, config_files: [..] }` from the
//!   `com.docker.compose.*` labels;
//! - `labels`: only the labels whose key starts with `com.docker.compose.`, `traefik.`, `caddy`
//!   or `org.opencontainers.image.`, values at most 500 characters and passed through
//!   [`redact::url`](ever_one_discovery_api::redact::url); a proxy option that may carry a
//!   credential keeps its key with the value `***`;
//! - `label_names`: the sorted keys of every other label, at most 100;
//! - `trimmed: true` when the facts above were cut to fit the inventory's 32 KiB per item.
//!
//! Links: `mounts` → `volume:<name>` per volume mount, `joins` → `network:<name>` per network
//! (not the engine's own `bridge`, `host`, `none`), `part_of` → its stack, `served_by` → its sites.
//!
//! **`volume`** (key `volume:<name>`): attrs `driver`, `mountpoint`, `compose_project`. An
//! anonymous volume (64 hexadecimal characters) is left out unless a container mounts it.
//!
//! **`network`** (key `network:<name>`): attrs `driver`, `scope`, `subnets` (array), `internal`
//! (bool). The engine's own `bridge`, `host`, `none` (and Podman's `podman`) are left out.
//!
//! **`stack`** (key `stack:<project>`, by `stacks`): one per Compose project. Attrs `services`
//! (sorted distinct names), `working_dir`, `config_files`, `containers` (count), `degraded: true`
//! when some but not all members run. State: running when every member runs, failed when any
//! member failed, stopped when none runs, else running and degraded. `managed` when every member
//! is. Each member links `part_of` → the stack.
//!
//! **`site`** (key `site:labels/<container>/<router or caddy label>`, by `routes.labels`): a
//! route declared in a container's labels, in the container's state. Attrs `proxy: "labels"`,
//! `grammar` (`router` for `traefik.http.routers.*` labels, `caddy` for `caddy` / `caddy_<n>`
//! labels), `names` (sorted), `paths` (when any), `tls` (bool), `upstreams`
//! (`["<container>:<port>"]`), `entrypoints` (router grammar, when any). Links `routes_to` → the
//! container; the container links `served_by` → the site.
//!
//! # Bounds
//!
//! An answer of the engine is at most 16 MiB ([`MAX_RESPONSE`]) and takes at most 5 s
//! ([`TIMEOUT`]); a scan reports at most 2,000 containers, 500 volumes and 200 networks; a label
//! value is at most 500 characters, a command 500 characters.

#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        reason = "assertions in tests are the point"
    )
)]

use std::collections::BTreeMap;
use std::sync::Arc;

use ever_one_discovery_api::{Item, ProbeSet};
use serde_json::Value;

mod api;
mod containers;
#[cfg_attr(
    not(unix),
    allow(
        dead_code,
        reason = "the stream is read on Unix; the tests run everywhere"
    )
)]
mod events;
mod routes;
mod stacks;

#[cfg(test)]
mod fixtures;

pub use api::{EngineApi, MAX_RESPONSE, NoAnswer, SocketEngine, TIMEOUT};
pub use containers::{
    BUILD_LABEL, EngineProbe, MANAGED_LABEL, MAX_COMMAND, MAX_CONTAINERS, MAX_LABEL_VALUE,
    MAX_NETWORKS, MAX_VOLUMES,
};
pub use events::{CHANGES, EngineEvents, MAX_EVENT_LINE, MAX_HEAD};
pub use routes::LabelRoutes;
pub use stacks::Stacks;

/// The probes and refiners of this crate, in the order they run: the [`EngineProbe`] (reading
/// the scanned host's engine socket), then [`Stacks`], then [`LabelRoutes`].
#[must_use]
pub fn probes() -> ProbeSet {
    ProbeSet::new()
        .with(Arc::new(EngineProbe::new()))
        .refined_by(Arc::new(Stacks))
        .refined_by(Arc::new(LabelRoutes))
}

/// The first `max` characters of `text`.
pub(crate) fn cut(text: &str, max: usize) -> String {
    text.chars().take(max).collect()
}

/// Sets the fact `name = value` unless the value is empty (`null`, `""`, `[]` or `{}`).
pub(crate) fn put(attrs: &mut BTreeMap<String, Value>, name: &str, value: Value) {
    let empty = match &value {
        Value::Null => true,
        Value::String(text) => text.is_empty(),
        Value::Array(items) => items.is_empty(),
        Value::Object(map) => map.is_empty(),
        Value::Bool(_) | Value::Number(_) => false,
    };
    if !empty {
        attrs.insert(name.to_owned(), value);
    }
}

/// Adds `item`, or replaces the item that has its key (a refiner's own earlier result) while
/// keeping the links, role and notes others gave it, so a refiner that runs twice changes nothing
/// the second time.
pub(crate) fn upsert(items: &mut Vec<Item>, item: Item) {
    match items.iter_mut().find(|have| have.key == item.key) {
        Some(have) => {
            let old = std::mem::replace(have, item);
            for link in old.links {
                have.add_link(&link.rel, link.to);
            }
            if have.role.is_none() {
                have.role = old.role;
            }
            for note in old.notes {
                have.note(note);
            }
        }
        None => items.push(item),
    }
}

/// The text at `path` inside an item's object fact `name` (`compose.project`).
pub(crate) fn inner<'a>(item: &'a Item, name: &str, path: &str) -> Option<&'a str> {
    item.attrs
        .get(name)?
        .get(path)?
        .as_str()
        .filter(|text| !text.is_empty())
}

#[cfg(test)]
mod tests;
