//! The `engine` probe: containers, volumes and networks, read through the engine's API.
//!
//! [`EngineProbe::scan`] only issues `GET`s; everything it reads goes through the pure parsers
//! [`container`], [`volume`] and [`network`], which the tests drive with fixtures.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use async_trait::async_trait;
use ever_one_discovery_api::inventory::{MAX_ATTRS_BYTES, MAX_NAME, key_of, rel};
use ever_one_discovery_api::{Host, Item, Probe, Skip, State, kinds, redact};
use serde_json::{Map, Value, json};

use crate::api::{EngineApi, NoAnswer, SocketEngine};
use crate::{cut, put};

/// The probe's id.
pub(crate) const ID: &str = "engine";

/// The most containers one scan reports (the engine lists the newest first).
pub const MAX_CONTAINERS: usize = 2_000;

/// The most volumes one scan reports.
pub const MAX_VOLUMES: usize = 500;

/// The most networks one scan reports.
pub const MAX_NETWORKS: usize = 200;

/// The longest label value a container item carries, in characters.
pub const MAX_LABEL_VALUE: usize = 500;

/// The longest command a container item carries, in characters.
pub const MAX_COMMAND: usize = 500;

/// The most names in a container's `label_names`.
pub(crate) const MAX_LABEL_NAMES: usize = 100;

/// The most entries in a container's `env`.
pub(crate) const MAX_ENV: usize = 200;

/// The most entries in a container's `ports`, `exposed`, `mounts` and `networks`, and in its
/// `labels` object (twice that).
pub(crate) const MAX_LIST: usize = 100;

/// The longest label key that is read at all; a longer one is ignored.
const MAX_LABEL_KEY: usize = 200;

/// The most labels read from one container, volume or network.
const MAX_LABELS_READ: usize = 1_000;

/// The most words of a command line that are read.
const MAX_WORDS: usize = 1_000;

/// What a container's `attrs` may weigh before [`fit`] trims them, leaving room under the
/// inventory's limit for the `trimmed` marker.
const BUDGET: usize = MAX_ATTRS_BYTES - 1_024;

/// The label whose value `true` says Ever One created the object.
pub const MANAGED_LABEL: &str = "ever.managed";

/// The label on the platform's own build containers (`ever-buildkitd` and each build's
/// `ever-build-<id>`, spec 032): they are its machinery, not what runs on the host, so the probe
/// leaves them out and their events are no change.
pub const BUILD_LABEL: &str = "ever.build";

/// The networks every engine creates by itself; they are not reported, and nothing links to
/// them.
pub(crate) const BUILTIN_NETWORKS: &[&str] = &["bridge", "host", "none", "podman"];

/// The label prefixes whose keys **and values** a container item keeps in `labels`; every other
/// label is listed by name only in `label_names`.
pub(crate) const KEPT_LABELS: &[&str] = &[
    "com.docker.compose.",
    "traefik.",
    "caddy",
    "org.opencontainers.image.",
];

/// The `engine` probe: what runs in the host's container engine.
///
/// Built with [`EngineProbe::new`] it reads the engine behind the host's
/// [`Host::engine_socket`]; built with [`EngineProbe::with_api`] it reads the given API and does
/// not look at the host's socket. It remembers whether the socket was there at its last scan, and
/// its copies share that. That memory is per scanner, not per agent: a scanner runs one probe
/// for all its scans, and the agent builds two scanners, each with its own probe (one answers
/// `inventory.scan`, the other checks the alias maps of `adopted.*`).
#[derive(Clone, Default)]
pub struct EngineProbe {
    api: Option<Arc<dyn EngineApi>>,
    /// `api` answers for the engine behind the host's socket: the socket is looked for first
    /// ([`EngineProbe::with_api_behind_socket`]).
    behind_socket: bool,
    /// Whether the host's socket was there at this probe's last scan.
    seen: Arc<AtomicBool>,
}

impl std::fmt::Debug for EngineProbe {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EngineProbe")
            .field(
                "api",
                &match (&self.api, self.behind_socket) {
                    (None, _) => "socket",
                    (Some(_), false) => "given",
                    (Some(_), true) => "given, behind the socket",
                },
            )
            .finish_non_exhaustive()
    }
}

impl EngineProbe {
    /// The probe that reads the engine behind the scanned host's socket.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// The probe that reads `api` instead of the host's socket.
    #[must_use]
    pub fn with_api(api: Arc<dyn EngineApi>) -> Self {
        Self {
            api: Some(api),
            ..Self::default()
        }
    }

    /// The probe that looks for the host's socket as [`EngineProbe::new`] does, then reads `api`
    /// instead of the engine on it: for tests of an engine that removes its socket while it
    /// restarts, on a host where nothing answers on a socket.
    #[must_use]
    pub fn with_api_behind_socket(api: Arc<dyn EngineApi>) -> Self {
        Self {
            api: Some(api),
            behind_socket: true,
            ..Self::default()
        }
    }
}

#[async_trait]
impl Probe for EngineProbe {
    fn id(&self) -> &'static str {
        ID
    }

    /// `GET /version`, then `/containers/json?all=1` and `/containers/<id>/json` per container,
    /// `/volumes` and `/networks`. Skipped when the host has no engine socket (none is set, or no
    /// such file: no engine here). An engine whose socket is there but that does not answer, or
    /// does not list its containers, did not answer ([`Skip::unanswered`]): the scan reports the
    /// probe failed, since it may be restarting, so its containers are not taken as gone. A socket
    /// this process may not open, or may not even look for (its directory is closed to it), is said
    /// as such and fails too: it is a permission to grant, not an absent engine. A socket that was
    /// there at the probe's last scan and is gone now did not answer, once: an engine that owns its
    /// socket removes it while it restarts, so the scan says the probe failed and nothing it found
    /// is taken as gone; still gone at the next scan, it is no engine here (skipped). A container
    /// whose inspection fails is reported from the list's entry; volumes and networks that cannot
    /// be listed are left out.
    async fn scan(&self, host: &Host) -> Result<Vec<Item>, Skip> {
        if let Some(api) = self.api.as_ref().filter(|_| !self.behind_socket) {
            return read(api.as_ref(), None).await;
        }
        let Some(socket) = host.engine_socket.as_ref() else {
            return Err(Skip::because(NO_SOCKET));
        };
        let looked = socket.try_exists();
        let was_there = self.seen.swap(matches!(looked, Ok(true)), Ordering::SeqCst);
        if was_there && matches!(looked, Ok(false)) {
            return Err(Skip::unanswered(gone(socket)));
        }
        there(looked, socket)?;
        match &self.api {
            Some(api) => read(api.as_ref(), Some(socket)).await,
            None => read(&SocketEngine::new(socket.clone()), Some(socket)).await,
        }
    }
}

/// Why the probe is skipped on a host without an engine socket.
const NO_SOCKET: &str = "the host has no container engine socket";

/// The words for an engine socket that was there at the probe's last scan and is gone now.
fn gone(socket: &std::path::Path) -> String {
    format!(
        "the container engine socket {} is gone since the last scan (the engine may be restarting)",
        socket.display()
    )
}

/// Whether the engine's socket is at `socket`, by what looking for it answered (`looked`): no
/// such file is no engine here (skipped); a socket this process may not look for, its directory
/// being closed to it, is a permission problem said as such (failed); any other answer (a path
/// through a file) is no engine here either.
pub(crate) fn there(looked: std::io::Result<bool>, socket: &std::path::Path) -> Result<(), Skip> {
    match looked {
        Ok(true) => Ok(()),
        Ok(false) => Err(Skip::because(NO_SOCKET)),
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
            Err(Skip::unanswered(denied(Some(socket))))
        }
        Err(e) => Err(Skip::because(format!(
            "{NO_SOCKET} at {} ({e})",
            socket.display()
        ))),
    }
}

/// The words for an engine socket this process may not open: the socket's path when it is
/// known.
fn denied(socket: Option<&std::path::Path>) -> String {
    socket.map_or_else(
        || "the agent may not open the container engine socket".to_owned(),
        |socket| format!("the agent may not open {}", socket.display()),
    )
}

/// Everything the engine behind `api` (at `socket`, when it is one) reports. An engine that does
/// not answer `/version` with an object, or does not list its containers, did not answer; a socket
/// this process may not open says so.
async fn read(api: &dyn EngineApi, socket: Option<&std::path::Path>) -> Result<Vec<Item>, Skip> {
    let unanswered = |why: NoAnswer, words: &str| match why {
        NoAnswer::Denied => Skip::unanswered(denied(socket)),
        NoAnswer::Silent => Skip::unanswered(words),
    };
    let silent = "no container engine answers on the socket";
    match api.ask("/version").await {
        Ok(version) if version.is_object() => {}
        Ok(_) => return Err(Skip::unanswered(silent)),
        Err(why) => return Err(unanswered(why, silent)),
    }
    let unlisted = "the container engine did not list its containers";
    let list = api
        .ask("/containers/json?all=1")
        .await
        .map_err(|why| unanswered(why, unlisted))?;
    let Some(summaries) = list.as_array() else {
        return Err(Skip::unanswered(unlisted));
    };
    let mut items = Vec::new();
    for summary in summaries.iter().take(MAX_CONTAINERS) {
        // The platform's own build containers are left out, as listed and as inspected.
        if is_build(summary) {
            continue;
        }
        let inspect = match summary.get("Id").and_then(Value::as_str) {
            Some(id) if safe_id(id) => api.get(&format!("/containers/{id}/json")).await,
            _ => None,
        };
        if inspect.as_ref().is_some_and(is_build) {
            continue;
        }
        items.extend(container(summary, inspect.as_ref()));
    }
    let mounted: BTreeSet<String> = items
        .iter()
        .flat_map(|item| item.linked(rel::MOUNTS).map(str::to_owned))
        .collect();
    if let Some(answer) = api.get("/volumes").await {
        let listed = answer.get("Volumes").and_then(Value::as_array);
        for raw in listed.into_iter().flatten().take(MAX_VOLUMES) {
            items.extend(volume(raw, &mounted));
        }
    }
    if let Some(answer) = api.get("/networks").await {
        for raw in answer.as_array().into_iter().flatten().take(MAX_NETWORKS) {
            items.extend(network(raw));
        }
    }
    for item in &mut items {
        ID.clone_into(&mut item.probe);
    }
    Ok(items)
}

/// Whether a container, as the engine lists or inspects it, is one of the platform's own build
/// containers ([`BUILD_LABEL`]).
fn is_build(container: &Value) -> bool {
    labels_at(container, &["/Config/Labels", "/Labels"]).contains_key(BUILD_LABEL)
}

/// Whether a container id can go into a request path as it is.
fn safe_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 128 && id.bytes().all(|b| b.is_ascii_alphanumeric())
}

/// The engine's word for a container's state, as an item [`State`]: `running` runs; `exited`,
/// `created` and `paused` (and Podman's `stopped` and `configured`) are stopped; `restarting`
/// and `dead` failed; anything else is unknown.
#[must_use]
pub(crate) fn state(status: &str) -> State {
    match status {
        "running" => State::Running,
        "exited" | "created" | "paused" | "stopped" | "configured" => State::Stopped,
        "restarting" | "dead" => State::Failed,
        _ => State::Unknown,
    }
}

/// The text at `pointer` in `value`, when it is a text that is not empty.
fn text<'a>(value: Option<&'a Value>, pointer: &str) -> Option<&'a str> {
    value?
        .pointer(pointer)?
        .as_str()
        .filter(|text| !text.is_empty())
}

/// One container as the engine lists it (`summary`, an entry of `GET /containers/json`) and
/// inspects it (`inspect`, `GET /containers/<id>/json`; `None` when that failed, and the item
/// then carries what the list says). `None` when the container has neither a name nor an id.
#[must_use]
pub(crate) fn container(summary: &Value, inspect: Option<&Value>) -> Option<Item> {
    let name = container_name(summary, inspect)?;
    let labels = labels_at(inspect.unwrap_or(summary), &["/Config/Labels", "/Labels"]);
    let status = inspect.map_or_else(
        || text(Some(summary), "/State"),
        |inspect| text(Some(inspect), "/State/Status"),
    );
    let mut item = Item::new(kinds::CONTAINER, &name, cut(&name, MAX_NAME))
        .in_state(status.map_or(State::Unknown, state));
    item.managed = labels
        .get(MANAGED_LABEL)
        .is_some_and(|value| value == "true");

    let either = |inspected: &str, listed: &str| {
        text(inspect, inspected).or_else(|| text(Some(summary), listed))
    };
    let attrs = &mut item.attrs;
    put(attrs, "id", either("/Id", "/Id").into());
    put(attrs, "image", either("/Config/Image", "/Image").into());
    put(attrs, "image_id", either("/Image", "/ImageID").into());
    // The list gives a number of seconds here; only the inspection's RFC 3339 text is kept.
    put(attrs, "created", text(inspect, "/Created").into());
    if inspect.is_some() {
        let restart = text(inspect, "/HostConfig/RestartPolicy/Name").unwrap_or("no");
        put(attrs, "restart", restart.into());
    }
    put(attrs, "ports", ports(summary, inspect).into());
    put(attrs, "exposed", exposed(summary, inspect).into());
    if let Some(env) = inspect
        .and_then(|i| i.pointer("/Config/Env"))
        .and_then(Value::as_array)
    {
        let entries = env.iter().filter_map(Value::as_str);
        put(attrs, "env", redact::variables(entries, MAX_ENV).into());
    }
    let mounts = mounts(summary, inspect);
    put(
        attrs,
        "mounts",
        mounts
            .iter()
            .map(Mount::to_value)
            .collect::<Vec<_>>()
            .into(),
    );
    let networks = networks(summary, inspect);
    put(
        attrs,
        "networks",
        networks
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>()
            .into(),
    );
    put(attrs, "command", command(summary, inspect).into());
    put(attrs, "user", text(inspect, "/Config/User").into());
    put(attrs, "health", health(inspect).into());
    put(attrs, "compose", compose(&labels).into());
    let (kept, names) = split_labels(&labels);
    put(attrs, "labels", Value::Object(kept));
    put(attrs, "label_names", names.into());
    fit(attrs);

    for mount in mounts.iter().filter(|mount| mount.kind == "volume") {
        item.add_link(rel::MOUNTS, key_of(kinds::VOLUME, &mount.source));
    }
    for name in networks
        .iter()
        .filter(|n| !BUILTIN_NETWORKS.contains(&n.as_str()))
    {
        item.add_link(rel::JOINS, key_of(kinds::NETWORK, name));
    }
    Some(item)
}

/// The container's name without the engine's leading `/`; its short id when it has no name.
fn container_name(summary: &Value, inspect: Option<&Value>) -> Option<String> {
    let listed = || {
        summary
            .get("Names")?
            .as_array()?
            .iter()
            .filter_map(Value::as_str)
            .map(|name| name.trim_start_matches('/'))
            // `/other/alias` is a legacy link's alias, not the container's own name.
            .find(|name| !name.is_empty() && !name.contains('/'))
    };
    let name = text(inspect, "/Name")
        .map(|name| name.trim_start_matches('/'))
        .filter(|name| !name.is_empty())
        .or_else(listed);
    match name {
        Some(name) => Some(name.to_owned()),
        None => text(inspect, "/Id")
            .or_else(|| text(Some(summary), "/Id"))
            .map(|id| id.chars().take(12).collect()),
    }
}

/// The labels at the first of `pointers` that holds an object: text values only, keys of at most
/// 200 characters, at most 1,000 of them.
pub(crate) fn labels_at(value: &Value, pointers: &[&str]) -> BTreeMap<String, String> {
    let Some(object) = pointers
        .iter()
        .find_map(|pointer| value.pointer(pointer).and_then(Value::as_object))
    else {
        return BTreeMap::new();
    };
    object
        .iter()
        .filter(|(key, _)| !key.is_empty() && key.chars().count() <= MAX_LABEL_KEY)
        .filter_map(|(key, value)| Some((key.clone(), value.as_str()?.to_owned())))
        .take(MAX_LABELS_READ)
        .collect()
}

/// `8080/tcp` as `(8080, "tcp")`; a spec without a protocol is TCP.
fn port_spec(spec: &str) -> Option<(u16, String)> {
    let (port, proto) = spec.split_once('/').unwrap_or((spec, "tcp"));
    Some((port.parse().ok()?, proto.to_ascii_lowercase()))
}

/// A number at `key` of `value` that fits a port.
fn port_at(value: &Value, key: &str) -> Option<u16> {
    let port = value.get(key)?;
    let port = port
        .as_u64()
        .or_else(|| port.as_str().and_then(|text| text.parse().ok()))?;
    u16::try_from(port).ok().filter(|port| *port != 0)
}

/// The published ports, sorted and without repeats: the bindings in force when the container
/// runs, the configured bindings when it does not, the list's entries without an inspection.
fn ports(summary: &Value, inspect: Option<&Value>) -> Vec<Value> {
    // (container port, protocol, host address, host port)
    let mut found: BTreeSet<(u16, String, String, u16)> = BTreeSet::new();
    let address = |value: &Value, key: &str| {
        value
            .get(key)
            .and_then(Value::as_str)
            .filter(|ip| !ip.is_empty())
            .unwrap_or("0.0.0.0")
            .to_owned()
    };
    if let Some(inspect) = inspect {
        for pointer in ["/NetworkSettings/Ports", "/HostConfig/PortBindings"] {
            let map = inspect.pointer(pointer).and_then(Value::as_object);
            for (spec, bindings) in map.into_iter().flatten() {
                let Some((container, proto)) = port_spec(spec) else {
                    continue;
                };
                for binding in bindings.as_array().into_iter().flatten() {
                    if let Some(host) = port_at(binding, "HostPort") {
                        let ip = address(binding, "HostIp");
                        found.insert((container, proto.clone(), ip, host));
                    }
                }
            }
            if !found.is_empty() {
                break;
            }
        }
    } else {
        for port in summary
            .get("Ports")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let (Some(container), Some(host)) =
                (port_at(port, "PrivatePort"), port_at(port, "PublicPort"))
            else {
                continue;
            };
            let proto = text(Some(port), "/Type")
                .unwrap_or("tcp")
                .to_ascii_lowercase();
            found.insert((container, proto, address(port, "IP"), host));
        }
    }
    found
        .into_iter()
        .take(MAX_LIST)
        .map(|(container, proto, host_ip, host)| {
            json!({ "host_ip": host_ip, "host": host, "container": container, "proto": proto })
        })
        .collect()
}

/// The exposed ports (`8080/tcp`), sorted by number.
fn exposed(summary: &Value, inspect: Option<&Value>) -> Vec<Value> {
    let mut found: BTreeSet<(u16, String)> = BTreeSet::new();
    if let Some(inspect) = inspect {
        let map = inspect
            .pointer("/Config/ExposedPorts")
            .and_then(Value::as_object);
        found.extend(
            map.into_iter()
                .flat_map(|map| map.keys())
                .filter_map(|s| port_spec(s)),
        );
    } else {
        for port in summary
            .get("Ports")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            if let Some(container) = port_at(port, "PrivatePort") {
                let proto = text(Some(port), "/Type")
                    .unwrap_or("tcp")
                    .to_ascii_lowercase();
                found.insert((container, proto));
            }
        }
    }
    found
        .into_iter()
        .take(MAX_LIST)
        .map(|(port, proto)| Value::from(format!("{port}/{proto}")))
        .collect()
}

/// One mount of a container.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Mount {
    /// `volume`, `bind` or `tmpfs` (another type is passed through by name).
    kind: String,
    /// The volume's name, or the host path; empty for a `tmpfs`.
    source: String,
    /// Where it is mounted inside the container.
    target: String,
    /// Whether the container may write to it.
    rw: bool,
}

impl Mount {
    fn to_value(&self) -> Value {
        json!({ "type": self.kind, "source": self.source, "target": self.target, "rw": self.rw })
    }
}

/// The container's mounts, sorted by target, one per target.
fn mounts(summary: &Value, inspect: Option<&Value>) -> Vec<Mount> {
    let mut by_target: BTreeMap<String, Mount> = BTreeMap::new();
    let listed = inspect
        .unwrap_or(summary)
        .get("Mounts")
        .and_then(Value::as_array);
    for raw in listed.into_iter().flatten() {
        let Some(target) = text(Some(raw), "/Destination") else {
            continue;
        };
        let name = text(Some(raw), "/Name");
        let kind = text(Some(raw), "/Type").map_or_else(
            || if name.is_some() { "volume" } else { "bind" }.to_owned(),
            |kind| cut(&kind.to_ascii_lowercase(), 32),
        );
        let source = match kind.as_str() {
            "volume" => name.unwrap_or_default(),
            "tmpfs" => "",
            _ => text(Some(raw), "/Source").unwrap_or_default(),
        };
        let rw = raw.get("RW").and_then(Value::as_bool).unwrap_or(true);
        by_target.entry(target.to_owned()).or_insert_with(|| Mount {
            kind,
            source: source.to_owned(),
            target: target.to_owned(),
            rw,
        });
    }
    // `--tmpfs /run` is configured apart from the other mounts.
    let tmpfs = inspect
        .and_then(|i| i.pointer("/HostConfig/Tmpfs"))
        .and_then(Value::as_object);
    for (target, options) in tmpfs.into_iter().flatten() {
        let read_only = options
            .as_str()
            .is_some_and(|options| options.split(',').any(|option| option.trim() == "ro"));
        by_target.entry(target.clone()).or_insert_with(|| Mount {
            kind: "tmpfs".to_owned(),
            source: String::new(),
            target: target.clone(),
            rw: !read_only,
        });
    }
    by_target.into_values().take(MAX_LIST).collect()
}

/// The names of the networks the container joins, sorted.
fn networks(summary: &Value, inspect: Option<&Value>) -> Vec<String> {
    let map = inspect
        .unwrap_or(summary)
        .pointer("/NetworkSettings/Networks")
        .and_then(Value::as_object);
    let names: BTreeSet<String> = map
        .into_iter()
        .flat_map(|map| map.keys().cloned())
        .collect();
    names.into_iter().take(MAX_LIST).collect()
}

/// The words at `pointer`: an array of texts, or one text.
fn words_at(value: &Value, pointer: &str) -> Vec<String> {
    match value.pointer(pointer) {
        Some(Value::Array(words)) => words
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect(),
        Some(Value::String(word)) => vec![word.clone()],
        _ => Vec::new(),
    }
}

/// The command the container runs (entrypoint, then arguments) without credential values, at
/// most [`MAX_COMMAND`] characters. Every argument is redacted whole: an argument of several
/// words is read as a line of its own, so a script handed to `sh -c` loses the values of its
/// credential options too, and a value of several words goes to its end.
fn command(summary: &Value, inspect: Option<&Value>) -> Option<String> {
    let given: Vec<String> = match inspect {
        Some(inspect) => {
            let mut words = words_at(inspect, "/Config/Entrypoint");
            words.extend(words_at(inspect, "/Config/Cmd"));
            words
        }
        None => words_at(summary, "/Command"),
    };
    let arguments: Vec<String> = given
        .into_iter()
        .filter(|argument| !argument.trim().is_empty())
        .take(MAX_WORDS)
        .collect();
    if arguments.is_empty() {
        return None;
    }
    Some(cut(&redact::arguments(&arguments).join(" "), MAX_COMMAND))
}

/// The state of the container's own health check: `healthy`, `unhealthy` or `starting`; `None`
/// when it defines none.
fn health(inspect: Option<&Value>) -> Option<&str> {
    text(inspect, "/State/Health/Status")
        .filter(|status| matches!(*status, "healthy" | "unhealthy" | "starting"))
}

/// The Compose facts of a container's labels: `{ project, service, working_dir, config_files }`
/// when it belongs to a Compose project.
fn compose(labels: &BTreeMap<String, String>) -> Option<Value> {
    let label = |key: &str| {
        labels
            .get(key)
            .map(String::as_str)
            .filter(|v| !v.is_empty())
    };
    let project = label("com.docker.compose.project")?;
    let mut out = Map::new();
    out.insert("project".to_owned(), cut(project, MAX_LABEL_VALUE).into());
    if let Some(service) = label("com.docker.compose.service") {
        out.insert("service".to_owned(), cut(service, MAX_LABEL_VALUE).into());
    }
    if let Some(dir) = label("com.docker.compose.project.working_dir") {
        out.insert("working_dir".to_owned(), cut(dir, MAX_LABEL_VALUE).into());
    }
    if let Some(files) = label("com.docker.compose.project.config_files") {
        let files: Vec<Value> = files
            .split(',')
            .map(str::trim)
            .filter(|file| !file.is_empty())
            .take(20)
            .map(|file| cut(file, MAX_LABEL_VALUE).into())
            .collect();
        if !files.is_empty() {
            out.insert("config_files".to_owned(), files.into());
        }
    }
    Some(Value::Object(out))
}

/// Whether a label is kept with its value (see [`KEPT_LABELS`]).
fn kept(key: &str) -> bool {
    KEPT_LABELS.iter().any(|prefix| key.starts_with(prefix))
}

/// Whether the value of the kept label `key` may hold a credential, so only its name is kept:
/// the option part of a proxy label (what follows the router, service or middleware name a
/// person chose) looks like a secret (`basicauth.users`, `headers.customrequestheaders.X-Api-Key`)
/// or configures a DNS provider, whose credentials go in the value.
#[must_use]
pub(crate) fn hidden(key: &str) -> bool {
    let option = if let Some(rest) = key.strip_prefix("traefik.") {
        // traefik.<http|tcp|udp>.<routers|services|middlewares|…>.<name>.<option>
        let parts: Vec<&str> = rest.splitn(4, '.').collect();
        match parts.as_slice() {
            ["http" | "tcp" | "udp", _, _, option] => *option,
            ["http" | "tcp" | "udp", ..] => "",
            _ => rest,
        }
    } else if key == "caddy" || key.starts_with("caddy_") || key.starts_with("caddy.") {
        key.split_once('.').map_or("", |(_, option)| option)
    } else {
        return false;
    };
    redact::secret_like(option)
        || option
            .split('.')
            .any(|word| word.eq_ignore_ascii_case("dns"))
}

/// The kept labels (values passed through [`redact::url`], at most [`MAX_LABEL_VALUE`]
/// characters, [`redact::REMOVED`] when [`hidden`]) and the sorted names of all other labels.
fn split_labels(labels: &BTreeMap<String, String>) -> (Map<String, Value>, Vec<Value>) {
    let mut out = Map::new();
    let mut names = Vec::new();
    for (key, value) in labels {
        if kept(key) {
            if out.len() < 2 * MAX_LIST {
                let value = if hidden(key) {
                    redact::REMOVED.to_owned()
                } else {
                    cut(&redact::url(value), MAX_LABEL_VALUE)
                };
                out.insert(key.clone(), value.into());
            }
        } else if names.len() < MAX_LABEL_NAMES {
            names.push(Value::from(key.as_str()));
        }
    }
    (out, names)
}

/// Trims `attrs` under the inventory's size limit: while they weigh too much, the heaviest fact
/// loses the second half of its entries (or goes, when it cannot be halved). A trimmed item
/// says so with `trimmed: true`. The same facts are always trimmed the same way.
pub(crate) fn fit(attrs: &mut BTreeMap<String, Value>) {
    let weight = |attrs: &BTreeMap<String, Value>| {
        serde_json::to_vec(attrs).map_or(usize::MAX, |bytes| bytes.len())
    };
    if weight(attrs) <= BUDGET {
        return;
    }
    while weight(attrs) > BUDGET {
        let Some(heaviest) = attrs
            .iter()
            .max_by_key(|(_, value)| value.to_string().len())
            .map(|(name, _)| name.clone())
        else {
            break;
        };
        if !attrs.get_mut(&heaviest).is_some_and(halve) {
            attrs.remove(&heaviest);
        }
    }
    attrs.insert("trimmed".to_owned(), Value::Bool(true));
}

/// Drops the second half of an array's or an object's entries; `false` when there is nothing to
/// halve.
fn halve(value: &mut Value) -> bool {
    match value {
        Value::Array(items) if items.len() > 1 => {
            items.truncate(items.len() / 2);
            true
        }
        Value::Object(map) if map.len() > 1 => {
            let gone: Vec<String> = map.keys().skip(map.len() / 2).cloned().collect();
            for key in gone {
                map.remove(&key);
            }
            true
        }
        _ => false,
    }
}

/// Whether a volume's name is one the engine made up (64 hexadecimal characters).
fn anonymous(name: &str) -> bool {
    name.len() == 64 && name.bytes().all(|b| b.is_ascii_hexdigit())
}

/// One volume of `GET /volumes`. `None` for an anonymous volume no container mounts (`mounted`
/// holds the keys containers link to with [`rel::MOUNTS`]).
#[must_use]
pub(crate) fn volume(raw: &Value, mounted: &BTreeSet<String>) -> Option<Item> {
    let name = text(Some(raw), "/Name")?;
    let mut item = Item::new(kinds::VOLUME, name, cut(name, MAX_NAME));
    if anonymous(name) && !mounted.contains(&item.key) {
        return None;
    }
    let labels = labels_at(raw, &["/Labels"]);
    item.managed = labels
        .get(MANAGED_LABEL)
        .is_some_and(|value| value == "true");
    put(&mut item.attrs, "driver", text(Some(raw), "/Driver").into());
    put(
        &mut item.attrs,
        "mountpoint",
        text(Some(raw), "/Mountpoint").into(),
    );
    let project = labels
        .get("com.docker.compose.project")
        .map(|p| cut(p, MAX_LABEL_VALUE));
    put(&mut item.attrs, "compose_project", project.into());
    Some(item)
}

/// One network of `GET /networks`. `None` for the engine's own networks ([`BUILTIN_NETWORKS`]).
#[must_use]
pub(crate) fn network(raw: &Value) -> Option<Item> {
    let name = text(Some(raw), "/Name")?;
    if BUILTIN_NETWORKS.contains(&name) {
        return None;
    }
    let mut item = Item::new(kinds::NETWORK, name, cut(name, MAX_NAME));
    let labels = labels_at(raw, &["/Labels"]);
    item.managed = labels
        .get(MANAGED_LABEL)
        .is_some_and(|value| value == "true");
    let subnets: BTreeSet<&str> = raw
        .pointer("/IPAM/Config")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|config| text(Some(config), "/Subnet"))
        .take(32)
        .collect();
    put(&mut item.attrs, "driver", text(Some(raw), "/Driver").into());
    put(&mut item.attrs, "scope", text(Some(raw), "/Scope").into());
    put(
        &mut item.attrs,
        "subnets",
        subnets.into_iter().collect::<Vec<_>>().into(),
    );
    let internal = raw
        .get("Internal")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    item.attrs.insert("internal".to_owned(), internal.into());
    Some(item)
}
