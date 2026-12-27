//! Compose files (the Compose Specification), read into a typed [`Compose`] document (spec 026 /
//! H05 decision 17). YAML merge keys (`<<: *anchor`) are applied first; then every key of the
//! file is either mapped into the document or listed as a [`Finding`] (the accounting property:
//! [`Compose::accounted`] holds every key path the file has, at the levels this reader reads key by
//! key: the file, a service, its `build`, `healthcheck` and `deploy` with `resources`, `limits` and
//! `restart_policy`). What the document does with the values (a stack, a report) is the caller's:
//! this reader maps syntax, not meaning.
//!
//! Interpolation (`${VAR}`), several files, `include`, `extends` and profiles are H37's; here such
//! values stay as written, each a finding, and such keys are findings. The one exception is a
//! stack's `ports` (spec 083 / H62): [`read_yaml_with`] reads them after interpolation; without
//! values, an entry with a variable publishes nothing and is a finding, keeping only the container
//! port the file writes, unpublished. Compose's escape is read here: in a value with no
//! interpolation, `$$` is a `$` (and [`write`] writes every `$` as `$$`, so a written file reads
//! back the same). The text is read under the limits every YAML file is read under
//! ([`ever_one_yaml`], its aliases bounded): a file past one, such as one whose aliases would add
//! more than [`ever_one_yaml::ALIASES_RATIO`] times what the whole file writes, is refused before
//! any alias is copied. Its value is built from that same pass's events, so one parser decides what
//! the file holds.

use std::collections::{BTreeMap, BTreeSet};

use serde::Serialize;
use serde_json::{Map, Value};

use crate::{Finding, ReadError};

mod interpolate;
mod stack;
mod values;

pub use interpolate::{Interpolated, Setter, Source, Variables, a_host, a_protocol};
pub use stack::{Stack, StackBuild, StackProbe, StackService, stack};

/// A Compose file, read.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Compose {
    /// The project's name (`name`), when the file states one.
    pub name: Option<String>,
    /// Its services, in the file's order.
    pub services: Vec<Service>,
    /// Its named volumes (top-level `volumes`).
    pub volumes: Vec<String>,
    /// The named volumes whose top-level definition makes them other than a plain local volume,
    /// which this reader does not read: `external` (but `external: false`), a `driver` other than
    /// `local`, or `driver_opts`. A `name` or `labels` change nothing about the volume. A reader of
    /// the mounts knows a volume is not a plain one.
    #[serde(skip)]
    pub volumes_configured: BTreeSet<String>,
    /// What was not mapped.
    pub findings: Vec<Finding>,
    /// The variables `ports` entries named, each with the source that gave it ([`read_yaml_with`];
    /// never a value).
    pub interpolated: Vec<Interpolated>,
    /// The variables any `ports` entry names, with values or without ([`read_yaml`] fills it too):
    /// the only ones [`read_yaml_with`] looks up, so a caller asks the person for these alone and
    /// passes no other (spec 083). Names, never a value.
    #[serde(skip)]
    pub port_variables: BTreeSet<String>,
    /// The `ports` entries written with a variable that gave no port, by key path
    /// (`services.web.ports.0`): one unset, required, or not a port once interpolated. A finding
    /// at each says why, naming the variable and its source, never a value.
    #[serde(skip)]
    pub unresolved_ports: BTreeSet<String>,
    /// Whether the file includes other Compose files (`include`), which this reader does not read
    /// (spec H37): a finding, and a reader of the services knows the file has more. An empty
    /// `include` includes none.
    #[serde(skip)]
    pub include: bool,
    /// The services, by name, whose `image` is kept as written because it interpolates (a finding
    /// says so). In every other image a `$` is a literal one, the file's `$$` read. By name, never
    /// by key path: `services.a.b.image` is the image of the service `a.b` or a key under `a`'s
    /// `b`.
    #[serde(skip)]
    pub images_as_written: BTreeSet<String>,
    /// Every key path mapped (`services.web.image`), for the accounting property.
    #[serde(skip)]
    pub mapped: BTreeSet<String>,
    /// The findings read in each service, by its name: their indexes in `findings`. A finding is
    /// its service's because it was read there, never because its path starts with the name
    /// (`services.db.replica` is `db`'s key or the service `db.replica`).
    #[serde(skip)]
    pub(crate) owned: BTreeMap<String, Vec<usize>>,
}

/// One service.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Service {
    /// Its key under `services`.
    pub name: String,
    /// `image`.
    pub image: Option<String>,
    /// `build`.
    pub build: Option<Build>,
    /// `command`, split as Compose splits a string (on whitespace, quotes kept together).
    pub command: Option<Vec<String>>,
    /// `entrypoint`, split the same way.
    pub entrypoint: Option<Vec<String>>,
    /// `environment` (a value of `None`: taken from the host's environment).
    pub environment: BTreeMap<String, Option<String>>,
    /// `env_file`.
    pub env_file: Vec<String>,
    /// `ports`.
    pub ports: Vec<PortMapping>,
    /// `expose`.
    pub expose: Vec<u16>,
    /// `volumes`.
    pub volumes: Vec<VolumeMount>,
    /// The entries of `volumes` the reader could not read as a mount (a long form with no `target`,
    /// an entry that is neither a string nor a map; `volumes` itself, when it is not a list, counts
    /// one), each a finding: a reader of the mounts knows one is missing.
    #[serde(skip)]
    pub volumes_unread: usize,
    /// Whether it mounts the volumes of other services or containers (`volumes_from`), which this
    /// reader does not read: a finding, and a reader of the mounts knows some are declared there.
    /// An empty one mounts none.
    #[serde(skip)]
    pub volumes_from: bool,
    /// Whether it extends another service (`extends`), which this reader does not apply (spec H37):
    /// a finding, and a reader of the service knows a part of it is declared there. An empty one
    /// extends none.
    #[serde(skip)]
    pub extends: bool,
    /// The keys it declares that this reader does not apply, and that change what runs or whether
    /// it runs, in the order the reader meets them: each key whose value the reader takes and
    /// cannot read (`restart: on-failure:3`, an `expose` range, a limit that is not a number) and
    /// each limit the reader does not read that a deploy would loosen if it dropped it
    /// (`deploy.resources.limits.pids`, `deploy.restart_policy.max_attempts`, `cpu_quota`,
    /// `cpu_period`, `cpuset` and `pids_limit`; `cpu_shares`, `cpu_count`, `cpu_percent`,
    /// `memswap_limit`, `blkio_config`, `storage_opt`, the protections of `security_opt` and
    /// another `runtime`), then `network_mode`, `profiles`, `secrets` and `configs` (each a finding
    /// too), then `networks` when it gives the service an alias or a fixed address (`aliases`,
    /// `ipv4_address`, `ipv6_address`, `link_local_ips`), and `links` when one names a service
    /// under another name (`db:database`). A reader of the service knows they are declared.
    #[serde(skip)]
    pub unapplied: Vec<&'static str>,
    /// `healthcheck`.
    pub healthcheck: Option<Healthcheck>,
    /// `depends_on`, by service.
    pub depends_on: Vec<Dependency>,
    /// `deploy.replicas` (or `scale`).
    pub replicas: Option<u32>,
    /// `deploy.resources.limits.cpus` (or `cpus`).
    pub cpus: Option<f64>,
    /// `deploy.resources.limits.memory` (or `mem_limit`), in bytes.
    pub memory_bytes: Option<u64>,
    /// `restart` (or `deploy.restart_policy.condition`).
    pub restart: Option<Restart>,
    /// `user`.
    pub user: Option<String>,
    /// `working_dir`.
    pub working_dir: Option<String>,
    /// `labels`.
    pub labels: BTreeMap<String, String>,
    /// `cap_add`.
    pub cap_add: Vec<String>,
    /// `cap_drop`.
    pub cap_drop: Vec<String>,
    /// `sysctls`.
    pub sysctls: BTreeMap<String, String>,
    /// `devices`.
    pub devices: Vec<String>,
    /// `shm_size`, in bytes.
    pub shm_size: Option<u64>,
    /// `tmpfs`.
    pub tmpfs: Vec<String>,
    /// `init`.
    pub init: Option<bool>,
    /// `stop_signal`.
    pub stop_signal: Option<String>,
    /// `stop_grace_period`, in seconds.
    pub stop_grace_period_s: Option<u32>,
    /// `ulimits`.
    pub ulimits: BTreeMap<String, Ulimit>,
    /// `privileged`.
    pub privileged: Option<bool>,
    /// `read_only`.
    pub read_only: Option<bool>,
    /// `hostname`.
    pub hostname: Option<String>,
    /// `extra_hosts` (`host:ip`).
    pub extra_hosts: Vec<String>,
    /// `container_name` (a target names containers itself: read, never used).
    pub container_name: Option<String>,
}

/// `build`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Build {
    /// `context` (or the string form).
    pub context: String,
    /// `dockerfile`.
    pub dockerfile: Option<String>,
    /// `target`.
    pub target: Option<String>,
    /// `args`.
    pub args: BTreeMap<String, String>,
}

/// One entry of `ports`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PortMapping {
    /// The container's port: the first of a range (`3000-3005`).
    pub target: u16,
    /// The last port of a container range (`3005` in `"3000-3005"`), when the file names one:
    /// `target` to this one, each to its own.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_last: Option<u16>,
    /// The host's port, when published: the first of a range (`8000-8010`).
    pub published: Option<u16>,
    /// The last port of a published range (`8010` in `"8000-8010:8000-8010"`), when the file
    /// publishes one: `published` to this one, each to its own.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub published_last: Option<u16>,
    /// The host address it is published on.
    pub host_ip: Option<String>,
    /// `tcp` or `udp`.
    pub protocol: String,
}

/// One entry of `volumes`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct VolumeMount {
    /// What is mounted.
    pub kind: MountKind,
    /// The named volume or the host path (none for an anonymous volume or a tmpfs).
    pub source: Option<String>,
    /// Where, in the container.
    pub target: String,
    /// Mounted read-only.
    pub read_only: bool,
}

/// What a volume entry mounts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MountKind {
    /// A named volume.
    Volume,
    /// A host path.
    Bind,
    /// A volume with no name (one per container).
    Anonymous,
    /// A `tmpfs`.
    Tmpfs,
}

/// `healthcheck`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Healthcheck {
    /// The command (`CMD` form: argv; `CMD-SHELL` form: `sh -c <command>`); empty when disabled.
    pub test: Vec<String>,
    /// `interval`, in seconds.
    pub interval_s: Option<u32>,
    /// `timeout`, in seconds.
    pub timeout_s: Option<u32>,
    /// `retries`.
    pub retries: Option<u32>,
    /// `start_period`, in seconds.
    pub start_period_s: Option<u32>,
    /// `disable: true` or `test: [NONE]`.
    pub disabled: bool,
}

/// One entry of `depends_on`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Dependency {
    /// The service.
    pub service: String,
    /// When it counts as up.
    pub condition: Condition,
}

/// `depends_on`'s condition.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Condition {
    /// `service_started` (the default).
    Started,
    /// `service_healthy`.
    Healthy,
    /// `service_completed_successfully`.
    Completed,
}

/// `restart`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Restart {
    /// `no`.
    No,
    /// `always`.
    Always,
    /// `on-failure`.
    OnFailure,
    /// `unless-stopped`.
    UnlessStopped,
}

/// One entry of `ulimits`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Ulimit {
    /// The soft limit.
    pub soft: i64,
    /// The hard limit.
    pub hard: i64,
}

impl Compose {
    /// Every key path the file had that this reading accounts for: mapped, or a finding.
    #[must_use]
    pub fn accounted(&self) -> BTreeSet<String> {
        self.mapped
            .iter()
            .cloned()
            .chain(self.findings.iter().map(|f| f.path.clone()))
            .collect()
    }
}

/// Reads a Compose file's YAML (merge keys applied). A `ports` entry written with a variable
/// publishes nothing, with a finding at it: only the container port the file writes is kept,
/// unpublished, and none when the container side has the variable ([`read_yaml_with`] reads it
/// with values).
///
/// # Errors
/// [`ReadError::Syntax`] for text that is not YAML, or past a limit every YAML file is read under
/// ([`ever_one_yaml::events`], with [`ever_one_yaml::Aliases::Bounded`]): more than 256 KiB, more
/// than one document, values nested deeper than 128 levels, more than 50,000 nodes, more than
/// 4 MiB of text once its tags are spelled out, or aliases that would add more than ten times
/// what the file writes (in nodes or in bytes of text; at least 50,000 nodes and 1 MiB may be
/// added, and never more than 100,000 nodes and 16 MiB), a key written twice, or a value
/// `serde_norway` would refuse (an integer past 64 bits, a scalar that is not what its core tag
/// says); a local tag other than Compose's own `!override` and `!reset`
/// ([`ever_one_yaml::build_compose`]), a merge (`<<`) of a value under one of them, one of them on
/// a key, a reset list item or file, a `!reset` key in a mapping that merges (`<<`), whatever the
/// merge holds, and a `!reset` key written again in its mapping; a key that is not text, and a
/// merge of something that is not a mapping; [`ReadError::Shape`] for YAML that is not a Compose
/// file (no `services` map, a service that is not a map).
pub fn read_yaml(text: &str) -> Result<Compose, ReadError> {
    read_yaml_in(text, Ask::Nothing)
}

/// [`read_yaml`], each `ports` entry's variables resolved from `variables` in Compose's order:
/// the person's values, then `.env`, then the file's inline default, then the sample file last
/// (spec 083 plan §4). Only those variables are looked up and only the port is kept;
/// [`Compose::interpolated`] says which source gave each. Every other value stays as written.
///
/// # Errors
/// As [`read_yaml`].
pub fn read_yaml_with(text: &str, variables: &Variables) -> Result<Compose, ReadError> {
    read_yaml_in(text, Ask::Given(variables))
}

/// [`read_yaml_with`], the file parsed once: `ask` is given the variables its `ports` entries name
/// ([`Compose::port_variables`]) before any is looked up, and answers the values to read them with,
/// so a caller passes the values of those names alone (spec 083; the file is parsed once for them).
///
/// # Errors
/// As [`read_yaml`].
pub fn read_yaml_asking<'a>(
    text: &str,
    ask: impl FnOnce(&BTreeSet<String>) -> Variables + 'a,
) -> Result<Compose, ReadError> {
    read_yaml_in(text, Ask::Asked(Box::new(ask)))
}

/// The caller's answer to the variables a read's `ports` entries name: their values.
type Answer<'a> = Box<dyn FnOnce(&BTreeSet<String>) -> Variables + 'a>;

/// The values a read interpolates its `ports` entries with.
enum Ask<'a> {
    /// None: an entry written with a variable publishes nothing.
    Nothing,
    /// These.
    Given(&'a Variables),
    /// The caller's answer, once the variables the entries name are known.
    Asked(Answer<'a>),
}

fn read_yaml_in(text: &str, ask: Ask<'_>) -> Result<Compose, ReadError> {
    // Built from the bounding pass's own events, never parsed a second time.
    let mut yaml = values::compose(text)?;
    // Every error of the merge is a merge of something that is not a mapping (a scalar, a list
    // item that is not a mapping); its own words name neither the rule nor what to do.
    yaml.apply_merge().map_err(|_| {
        ReadError::Syntax(
            "the file merges (`<<`) something that is not a mapping: merge a mapping, or a list \
             of mappings"
                .to_owned(),
        )
    })?;
    // JSON maps sort their keys: the services' order is the YAML mapping's.
    let order: Vec<String> = yaml
        .get("services")
        .and_then(serde_norway::Value::as_mapping)
        .map(|m| {
            m.keys()
                .filter_map(|k| k.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    let json = serde_json::to_value(&yaml).map_err(|e| {
        let why = e.to_string();
        ReadError::Syntax(if why.contains("key must be a string") {
            "the file has a key that is not text (null, a list or a mapping): write each key as \
             text"
                .to_owned()
        } else {
            why
        })
    })?;
    read_in(&json, &order, ask)
}

/// Reads a Compose document already parsed (JSON, or YAML converted); a `ports` entry written
/// with a variable publishes nothing, as by [`read_yaml`].
///
/// # Errors
/// [`ReadError::Shape`] for a document that is not a Compose file.
pub fn read(doc: &Value) -> Result<Compose, ReadError> {
    read_in(doc, &[], Ask::Nothing)
}

/// [`read`], each `ports` entry's variables resolved from `variables`, as [`read_yaml_with`].
///
/// # Errors
/// As [`read`].
pub fn read_with(doc: &Value, variables: &Variables) -> Result<Compose, ReadError> {
    read_in(doc, &[], Ask::Given(variables))
}

/// [`read`], the services in `order` (the file's), then any other; `ports` read with the values
/// `ask` gives.
fn read_in(doc: &Value, order: &[String], ask: Ask<'_>) -> Result<Compose, ReadError> {
    let Some(top) = doc.as_object() else {
        return Err(ReadError::shape("", "a Compose file is a map"));
    };
    let Some(services) = top.get("services").and_then(Value::as_object) else {
        return Err(ReadError::shape(
            "services",
            "a Compose file has a `services` map",
        ));
    };
    let mut out = Compose::default();
    let mut services = services.clone();
    // Every name the `ports` entries take, known before any value is looked up.
    for service in services.values() {
        interpolate::port_variables(service, &mut out.port_variables);
    }
    let asked: Variables;
    let variables = match ask {
        Ask::Nothing => None,
        Ask::Given(variables) => Some(variables),
        Ask::Asked(ask) => {
            asked = ask(&out.port_variables);
            Some(&asked)
        }
    };
    for (name, service) in &mut services {
        let path = format!("services.{name}");
        let start = out.findings.len();
        interpolate::ports(
            service,
            &path,
            variables,
            &mut out.findings,
            &mut out.interpolated,
            &mut out.unresolved_ports,
        );
        if service
            .get("image")
            .and_then(Value::as_str)
            .is_some_and(interpolates)
        {
            out.images_as_written.insert(name.clone());
        }
        unescape(service, &path, &mut out.findings);
        own(&mut out, name, start);
    }
    out.include = top.get("include").is_some_and(declares);
    let mut keys = Keys::new(top, "");
    keys.take("services");
    out.name = keys.string("name");
    if let Some(volumes) = keys.take("volumes").and_then(Value::as_object) {
        for (name, definition) in volumes {
            out.volumes.push(name.clone());
            out.mapped.insert(format!("volumes.{name}"));
            // `external: false` and `driver: local` are Compose's defaults, and a `name` or
            // `labels` change nothing about the volume.
            let configured = definition.as_object().is_some_and(|keys| {
                keys.iter().any(|(key, value)| match key.as_str() {
                    "external" => declares(value) && !is_false(value),
                    "driver" => declares(value) && value.as_str() != Some("local"),
                    "driver_opts" => declares(value),
                    _ => false,
                })
            });
            if configured {
                out.volumes_configured.insert(name.clone());
            }
        }
    }
    keys.mapped.insert("services".into());
    let mut names: Vec<&String> = order.iter().filter(|n| services.contains_key(*n)).collect();
    names.extend(services.keys().filter(|n| !order.contains(n)));
    for name in names {
        let value = &services[name];
        let path = format!("services.{name}");
        let Some(map) = value.as_object() else {
            // The name as `ever-one-yaml` shows the file's text in a refusal.
            return Err(ReadError::shape(
                format!("services.{}", ever_one_yaml::shown(name)),
                "a service is a map",
            ));
        };
        let mut service = Keys::new(map, &path);
        let one = read_service(name, &mut service);
        out.services.push(one);
        let start = out.findings.len();
        service.finish(&mut out.findings, &mut out.mapped);
        own(&mut out, name, start);
    }
    for key in keys.rest() {
        let finding = if key.starts_with("x-") {
            Finding::ignored(
                key,
                "an extension field (a template for anchors), not a setting",
            )
        } else if key == "version" {
            Finding::ignored(key, "obsolete in the Compose Specification")
        } else {
            Finding::unsupported(key, "not read by the Compose import")
        };
        out.findings.push(finding);
    }
    out.mapped.extend(keys.mapped);
    Ok(out)
}

/// The findings from `start` on, read in the service `name`, as its own.
fn own(out: &mut Compose, name: &str, start: usize) {
    if out.findings.len() > start {
        out.owned
            .entry(name.to_owned())
            .or_default()
            .extend(start..out.findings.len());
    }
}

/// Compose's escape in every value under `path`: a value with no interpolation has each `$$`
/// read as `$`; one with interpolation (a `$` not doubled) stays as written, a finding.
fn unescape(value: &mut Value, path: &str, findings: &mut Vec<Finding>) {
    match value {
        Value::String(text) => {
            if interpolates(text) {
                findings.push(Finding::unsupported(
                    path,
                    "interpolation (`$VAR`, `${VAR}`) is resolved by spec H37; kept as written",
                ));
            } else if text.contains("$$") {
                *text = text.replace("$$", "$");
            }
        }
        Value::Array(items) => {
            for (i, item) in items.iter_mut().enumerate() {
                unescape(item, &format!("{path}.{i}"), findings);
            }
        }
        Value::Object(map) => {
            for (key, item) in map.iter_mut() {
                unescape(item, &format!("{path}.{key}"), findings);
            }
        }
        _ => {}
    }
}

/// Whether `value` declares something: an empty list, mapping or text, or a null, declares nothing,
/// and Compose reads the file as if its key were absent (`volumes_from: []`, `include: []`).
fn declares(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::String(text) => !text.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(map) => !map.is_empty(),
        _ => true,
    }
}

/// Whether `value` is `false` as Compose reads a boolean (`false`, or the text `false` or `no`).
fn is_false(value: &Value) -> bool {
    matches!(value, Value::Bool(false)) || matches!(value.as_str(), Some("false" | "no"))
}

/// Whether `text` has a `$` that is not part of a `$$` escape.
fn interpolates(text: &str) -> bool {
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        if c == '$' && chars.next() != Some('$') {
            return true;
        }
    }
    false
}

/// Every `$` of every value as `$$`, so that Compose reads it as written.
fn escape(value: &mut Value) {
    match value {
        Value::String(text) if text.contains('$') => *text = text.replace('$', "$$"),
        Value::Array(items) => items.iter_mut().for_each(escape),
        Value::Object(map) => map.values_mut().for_each(escape),
        _ => {}
    }
}

/// The keys of one map, taken one by one; what is left over is a finding.
struct Keys<'a> {
    map: &'a Map<String, Value>,
    path: String,
    taken: BTreeSet<String>,
    mapped: BTreeSet<String>,
    findings: Vec<Finding>,
}

impl<'a> Keys<'a> {
    fn new(map: &'a Map<String, Value>, path: &str) -> Self {
        Self {
            map,
            path: path.to_owned(),
            taken: BTreeSet::new(),
            mapped: BTreeSet::new(),
            findings: Vec::new(),
        }
    }

    fn at(&self, key: &str) -> String {
        if self.path.is_empty() {
            key.to_owned()
        } else {
            format!("{}.{key}", self.path)
        }
    }

    /// The value of `key`, counted as mapped.
    fn take(&mut self, key: &str) -> Option<&'a Value> {
        let value = self.map.get(key)?;
        self.taken.insert(key.to_owned());
        self.mapped.insert(self.at(key));
        Some(value)
    }

    /// Whether the map's `key`, taken or not, declares something ([`declares`]).
    fn declares(&self, key: &str) -> bool {
        self.map.get(key).is_some_and(declares)
    }

    /// `key` as a finding of its own (read, not mapped).
    fn note(&mut self, key: &str, finding: impl FnOnce(String) -> Finding) {
        if self.map.contains_key(key) {
            self.taken.insert(key.to_owned());
            let path = self.at(key);
            self.findings.push(finding(path));
        }
    }

    fn string(&mut self, key: &str) -> Option<String> {
        self.take(key).and_then(scalar)
    }

    fn bool(&mut self, key: &str) -> Option<bool> {
        self.take(key).and_then(|v| match v {
            Value::Bool(b) => Some(*b),
            Value::String(s) => match s.as_str() {
                "true" | "yes" => Some(true),
                "false" | "no" => Some(false),
                _ => None,
            },
            _ => None,
        })
    }

    fn strings(&mut self, key: &str) -> Vec<String> {
        match self.take(key) {
            Some(Value::Array(items)) => items.iter().filter_map(scalar).collect(),
            Some(other) => scalar(other).into_iter().collect(),
            None => Vec::new(),
        }
    }

    /// A `KEY=value` list or a map, as a map.
    fn pairs(&mut self, key: &str) -> BTreeMap<String, Option<String>> {
        match self.take(key) {
            Some(Value::Object(map)) => map
                .iter()
                .map(|(k, v)| (k.clone(), if v.is_null() { None } else { scalar(v) }))
                .collect(),
            Some(Value::Array(items)) => items
                .iter()
                .filter_map(scalar)
                .map(|item| match item.split_once('=') {
                    Some((k, v)) => (k.to_owned(), Some(v.to_owned())),
                    None => (item, None),
                })
                .collect(),
            _ => BTreeMap::new(),
        }
    }

    fn rest(&self) -> Vec<String> {
        self.map
            .keys()
            .filter(|k| !self.taken.contains(*k))
            .map(|k| self.at(k))
            .collect()
    }

    /// Hands what was mapped and found to the document; the keys not taken are unsupported.
    fn finish(self, findings: &mut Vec<Finding>, mapped: &mut BTreeSet<String>) {
        let rest = self.rest();
        findings.extend(self.findings);
        for key in rest {
            findings.push(Finding::unsupported(key, "not read by the Compose import"));
        }
        mapped.extend(self.mapped);
    }
}

/// A string, number or boolean as text.
fn scalar(v: &Value) -> Option<String> {
    match v {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}

#[allow(
    clippy::too_many_lines,
    reason = "one key after another, as the Compose Specification lists them"
)]
fn read_service(name: &str, keys: &mut Keys<'_>) -> Service {
    let mut s = Service {
        name: name.to_owned(),
        image: keys.string("image"),
        ..Service::default()
    };
    match keys.take("build") {
        Some(Value::Object(build)) => {
            let mut b = Keys::new(build, &keys.at("build"));
            s.build = Some(read_build(&mut b));
            b.finish(&mut keys.findings, &mut keys.mapped);
        }
        Some(other) => {
            s.build = Some(Build {
                context: scalar(other).unwrap_or_else(|| ".".into()),
                ..Build::default()
            });
        }
        None => {}
    }
    s.command = keys.take("command").map(command);
    s.entrypoint = keys.take("entrypoint").map(command);
    s.environment = keys.pairs("environment");
    s.env_file = match keys.take("env_file") {
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(|i| scalar(i).or_else(|| i.get("path").and_then(scalar)))
            .collect(),
        Some(other) => scalar(other).into_iter().collect(),
        None => Vec::new(),
    };
    if let Some(Value::Array(ports)) = keys.take("ports") {
        s.ports = ports.iter().filter_map(port).collect();
    }
    let exposed = keys.take("expose");
    s.expose = exposed
        .map(|v| match v {
            Value::Array(items) => items.iter().map(scalar).collect(),
            other => vec![scalar(other)],
        })
        .unwrap_or_default()
        .into_iter()
        .filter_map(|p| p?.split('/').next()?.parse().ok())
        .collect();
    // A value the reader takes and cannot read is a key not applied: an `expose` range
    // (`3000-3005`) or anything but a port.
    let one_port = |p: &Value| {
        scalar(p).is_some_and(|p| {
            p.split('/')
                .next()
                .and_then(|p| p.parse::<u16>().ok())
                .is_some_and(|p| p > 0)
        })
    };
    let unread_expose = match exposed {
        Some(Value::Array(items)) => !items.iter().all(one_port),
        Some(other) => declares(other) && !one_port(other),
        None => false,
    };
    if unread_expose {
        s.unapplied.push("expose");
    }
    // A mount the reader cannot read is said and counted, never left out quietly.
    match keys.take("volumes") {
        Some(Value::Array(volumes)) => {
            let at = keys.at("volumes");
            for (i, entry) in volumes.iter().enumerate() {
                if let Some(mount) = volume(entry) {
                    s.volumes.push(mount);
                } else {
                    s.volumes_unread += 1;
                    keys.findings.push(Finding::unsupported(
                        format!("{at}.{i}"),
                        "a mount with no `target`, or neither a string nor a map: not read by \
                         the Compose import",
                    ));
                }
            }
        }
        Some(_) => {
            s.volumes_unread = 1;
            let at = keys.at("volumes");
            keys.findings.push(Finding::unsupported(
                at,
                "not a list of mounts: not read by the Compose import",
            ));
        }
        None => {}
    }
    if let Some(check) = keys.take("healthcheck").and_then(Value::as_object) {
        let mut h = Keys::new(check, &keys.at("healthcheck"));
        s.healthcheck = Some(healthcheck(&mut h));
        h.finish(&mut keys.findings, &mut keys.mapped);
    }
    s.depends_on = match keys.take("depends_on") {
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(scalar)
            .map(|service| Dependency {
                service,
                condition: Condition::Started,
            })
            .collect(),
        Some(Value::Object(map)) => map
            .iter()
            .map(|(service, how)| Dependency {
                service: service.clone(),
                condition: match how.get("condition").and_then(Value::as_str) {
                    Some("service_healthy") => Condition::Healthy,
                    Some("service_completed_successfully") => Condition::Completed,
                    _ => Condition::Started,
                },
            })
            .collect(),
        _ => Vec::new(),
    };
    // By service, whichever form the file uses: start order does not depend on it.
    s.depends_on.sort_by(|a, b| a.service.cmp(&b.service));
    if let Some(deploy) = keys.take("deploy").and_then(Value::as_object) {
        let mut d = Keys::new(deploy, &keys.at("deploy"));
        let replicas = d.take("replicas");
        s.replicas = replicas
            .and_then(Value::as_u64)
            .and_then(|n| u32::try_from(n).ok());
        unread(
            &mut s.unapplied,
            "deploy.replicas",
            replicas,
            s.replicas.is_some(),
        );
        if let Some(resources) = d.take("resources").and_then(Value::as_object) {
            let mut r = Keys::new(resources, &d.at("resources"));
            if let Some(limits) = r.take("limits").and_then(Value::as_object) {
                let mut l = Keys::new(limits, &r.at("limits"));
                let cpus = l.take("cpus");
                s.cpus = cpus.and_then(number);
                unread(
                    &mut s.unapplied,
                    "deploy.resources.limits.cpus",
                    cpus,
                    s.cpus.is_some(),
                );
                let memory = l.take("memory");
                s.memory_bytes = memory.and_then(scalar).as_deref().and_then(bytes);
                let read = s.memory_bytes.is_some();
                unread(
                    &mut s.unapplied,
                    "deploy.resources.limits.memory",
                    memory,
                    read,
                );
                // A process limit not read is one a deploy would loosen.
                if l.declares("pids") {
                    s.unapplied.push("deploy.resources.limits.pids");
                }
                l.finish(&mut keys.findings, &mut keys.mapped);
            }
            r.finish(&mut keys.findings, &mut keys.mapped);
        }
        if let Some(policy) = d.take("restart_policy").and_then(Value::as_object) {
            let mut p = Keys::new(policy, &d.at("restart_policy"));
            let condition = p.take("condition");
            s.restart = condition.and_then(scalar).as_deref().and_then(restart);
            let read = s.restart.is_some();
            unread(
                &mut s.unapplied,
                "deploy.restart_policy.condition",
                condition,
                read,
            );
            // A retry count not read: a deploy would restart the service for ever.
            if p.declares("max_attempts") {
                s.unapplied.push("deploy.restart_policy.max_attempts");
            }
            p.finish(&mut keys.findings, &mut keys.mapped);
        }
        d.finish(&mut keys.findings, &mut keys.mapped);
    }
    if s.replicas.is_none() {
        let scale = keys.take("scale");
        s.replicas = scale
            .and_then(Value::as_u64)
            .and_then(|n| u32::try_from(n).ok());
        unread(&mut s.unapplied, "scale", scale, s.replicas.is_some());
    }
    if s.cpus.is_none() {
        let cpus = keys.take("cpus");
        s.cpus = cpus.and_then(number);
        unread(&mut s.unapplied, "cpus", cpus, s.cpus.is_some());
    }
    if s.memory_bytes.is_none() {
        let memory = keys.take("mem_limit");
        s.memory_bytes = memory.and_then(scalar).as_deref().and_then(bytes);
        let read = s.memory_bytes.is_some();
        unread(&mut s.unapplied, "mem_limit", memory, read);
    }
    // `on-failure:3` (a retry count) is not read: the key is not applied.
    let policy = keys.take("restart");
    let text = policy.and_then(scalar);
    if let Some(text) = &text {
        s.restart = restart(text);
    }
    let read = text.as_deref().and_then(restart).is_some();
    unread(&mut s.unapplied, "restart", policy, read);
    s.user = keys.string("user");
    s.working_dir = keys.string("working_dir");
    s.labels = keys
        .pairs("labels")
        .into_iter()
        .map(|(k, v)| (k, v.unwrap_or_default()))
        .collect();
    s.cap_add = keys.strings("cap_add");
    s.cap_drop = keys.strings("cap_drop");
    s.sysctls = keys
        .pairs("sysctls")
        .into_iter()
        .map(|(k, v)| (k, v.unwrap_or_default()))
        .collect();
    s.devices = match keys.take("devices") {
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(|i| scalar(i).or_else(|| i.get("source").and_then(scalar)))
            .collect(),
        _ => Vec::new(),
    };
    s.shm_size = keys.string("shm_size").as_deref().and_then(bytes);
    s.tmpfs = keys.strings("tmpfs");
    s.init = keys.bool("init");
    s.stop_signal = keys.string("stop_signal");
    s.stop_grace_period_s = keys
        .string("stop_grace_period")
        .as_deref()
        .and_then(seconds);
    if let Some(Value::Object(limits)) = keys.take("ulimits") {
        s.ulimits = limits
            .iter()
            .filter_map(|(name, v)| {
                let limit = match v {
                    Value::Number(n) => {
                        let n = n.as_i64()?;
                        Ulimit { soft: n, hard: n }
                    }
                    Value::Object(m) => Ulimit {
                        soft: m.get("soft").and_then(Value::as_i64)?,
                        hard: m.get("hard").and_then(Value::as_i64)?,
                    },
                    _ => return None,
                };
                Some((name.clone(), limit))
            })
            .collect();
    }
    s.privileged = keys.bool("privileged");
    s.read_only = keys.bool("read_only");
    s.hostname = keys.string("hostname");
    s.extra_hosts = match keys.take("extra_hosts") {
        Some(Value::Object(map)) => map
            .iter()
            .filter_map(|(host, ip)| Some(format!("{host}:{}", scalar(ip)?)))
            .collect(),
        Some(Value::Array(items)) => items.iter().filter_map(scalar).collect(),
        _ => Vec::new(),
    };
    s.container_name = keys.string("container_name");
    // Not read, each a finding: a reader of the service knows what is declared there, when
    // something is.
    s.volumes_from = keys.declares("volumes_from");
    s.extends = keys.declares("extends");
    // The CPU and process limits the reader does not read, which a deploy would loosen, the other
    // limits, the protections and the runtime it would drop, then the keys noted and not applied.
    s.unapplied.extend(
        [
            "cpu_quota",
            "cpu_period",
            "cpuset",
            "pids_limit",
            "cpu_shares",
            "cpu_count",
            "cpu_percent",
            "memswap_limit",
            "blkio_config",
            "storage_opt",
            "security_opt",
            "runtime",
            "network_mode",
            "profiles",
            "secrets",
            "configs",
        ]
        .into_iter()
        .filter(|key| keys.declares(key)),
    );
    // Another name or a fixed address on a network, or a service linked under an alias: names the
    // stack's one network does not give.
    let named = |network: &Value| {
        ["aliases", "ipv4_address", "ipv6_address", "link_local_ips"]
            .iter()
            .any(|key| network.get(*key).is_some_and(declares))
    };
    if let Some(Value::Object(networks)) = keys.map.get("networks")
        && networks.values().any(named)
    {
        s.unapplied.push("networks");
    }
    let aliased = |link: &Value| {
        link.as_str()
            .and_then(|link| link.split_once(':'))
            .is_some_and(|(service, alias)| service != alias)
    };
    if let Some(Value::Array(links)) = keys.map.get("links")
        && links.iter().any(aliased)
    {
        s.unapplied.push("links");
    }
    keys.note("networks", |path| {
        Finding::ignored(
            path,
            "the services of a stack share their environment's network",
        )
    });
    keys.note("network_mode", |path| {
        Finding::unsupported(path, "a process runs on its environment's network")
    });
    keys.note("profiles", |path| {
        Finding::unsupported(path, "profiles are not applied (spec H37)")
    });
    keys.note("extends", |path| {
        Finding::unsupported(path, "`extends` is not applied (spec H37)")
    });
    keys.note("secrets", |path| {
        Finding::unsupported(
            path,
            "Compose secrets map to the environment's secrets (spec H09)",
        )
    });
    keys.note("configs", |path| {
        Finding::unsupported(
            path,
            "Compose configs map to configuration files (spec H09)",
        )
    });
    keys.note("logging", |path| {
        Finding::ignored(path, "the node keeps every process's lines itself")
    });
    s
}

/// Notes `key` as not applied (into a service's [`Service::unapplied`]) when the file declares a
/// `value` the reader did not `read`.
fn unread(unapplied: &mut Vec<&'static str>, key: &'static str, value: Option<&Value>, read: bool) {
    if !read && value.is_some_and(declares) {
        unapplied.push(key);
    }
}

fn read_build(keys: &mut Keys<'_>) -> Build {
    Build {
        context: keys.string("context").unwrap_or_else(|| ".".into()),
        dockerfile: keys.string("dockerfile"),
        target: keys.string("target"),
        args: keys
            .pairs("args")
            .into_iter()
            .map(|(k, v)| (k, v.unwrap_or_default()))
            .collect(),
    }
}

/// A command as Compose reads it: a list as is, a string split on whitespace outside quotes.
fn command(v: &Value) -> Vec<String> {
    match v {
        Value::Array(items) => items.iter().filter_map(scalar).collect(),
        other => scalar(other).map(|s| split_words(&s)).unwrap_or_default(),
    }
}

fn split_words(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut word = String::new();
    let mut quote: Option<char> = None;
    let mut started = false;
    for c in text.chars() {
        match (quote, c) {
            (None, '"' | '\'') => {
                quote = Some(c);
                started = true;
            }
            (Some(q), c) if c == q => quote = None,
            (None, c) if c.is_whitespace() => {
                if started {
                    out.push(std::mem::take(&mut word));
                    started = false;
                }
            }
            (_, c) => {
                word.push(c);
                started = true;
            }
        }
    }
    if started {
        out.push(word);
    }
    out
}

/// `"8080:80"`, `"127.0.0.1:8080:80/udp"`, `"80"`, or the long form. An empty host address is none:
/// every interface, as Compose reads it.
fn port(v: &Value) -> Option<PortMapping> {
    if let Value::Object(m) = v {
        // A port, or a range written as text (`published: "8000-8010"`).
        let published = m.get("published").and_then(scalar);
        let (published, published_last) = match published.as_deref().map(range) {
            Some(Some((first, last))) => (Some(first), last),
            _ => (None, None),
        };
        return Some(PortMapping {
            // The long form's `target` is one port: Compose reads no range there.
            target: u16::try_from(m.get("target")?.as_u64()?).ok()?,
            target_last: None,
            published,
            published_last,
            host_ip: m.get("host_ip").and_then(scalar).filter(|h| !h.is_empty()),
            protocol: m
                .get("protocol")
                .and_then(scalar)
                .unwrap_or_else(|| "tcp".into()),
        });
    }
    let text = scalar(v)?;
    let (spec, protocol) = text
        .split_once('/')
        .map_or((text.as_str(), "tcp"), |(s, p)| (s, p));
    let parts: Vec<&str> = spec.rsplitn(3, ':').collect();
    let (target, published, host_ip) = match parts.as_slice() {
        [target] => (*target, None, None),
        [target, published] => (*target, Some(*published), None),
        [target, published, host] => (*target, Some(*published), Some(*host)),
        _ => return None,
    };
    // A range (`8000-8001`) maps its first port, and keeps its last: a published one and a
    // container one.
    let first = |p: &str| p.split('-').next().and_then(|n| n.parse::<u16>().ok());
    Some(PortMapping {
        target: first(target)?,
        target_last: range(target).and_then(|(_, last)| last),
        published: published.and_then(first),
        published_last: published.and_then(range).and_then(|(_, last)| last),
        host_ip: host_ip
            .filter(|h| !h.is_empty())
            .map(|h| h.trim_matches(['[', ']']).to_owned()),
        protocol: protocol.to_owned(),
    })
}

/// `p` in the short form (`"127.0.0.1:8000-8010:8000-8010/tcp"`, `"127.0.0.1::3000-3005"` with
/// no published port), which reads back as `p`: how a container range is written.
fn short_port(p: &PortMapping) -> String {
    let span = |first: u16, last: Option<u16>| {
        last.map_or_else(|| first.to_string(), |last| format!("{first}-{last}"))
    };
    let mut out = String::new();
    if let Some(ip) = &p.host_ip {
        if ip.contains(':') {
            out.push('[');
            out.push_str(ip);
            out.push(']');
        } else {
            out.push_str(ip);
        }
        out.push(':');
    }
    if let Some(published) = p.published {
        out.push_str(&span(published, p.published_last));
        out.push(':');
    } else if p.host_ip.is_some() {
        out.push(':');
    }
    out.push_str(&span(p.target, p.target_last));
    out.push('/');
    out.push_str(&p.protocol);
    out
}

/// `text` as a port (`8080`) or a range of them (`8000-8010`, the last not below the first): its
/// first port, and its last when it is a range of more than one.
fn range(text: &str) -> Option<(u16, Option<u16>)> {
    let Some((low, high)) = text.split_once('-') else {
        return Some((text.parse().ok()?, None));
    };
    let (low, high) = (low.parse::<u16>().ok()?, high.parse::<u16>().ok()?);
    (high >= low).then_some((low, (high > low).then_some(high)))
}

/// `"data:/var/lib/x"`, `"./conf:/etc/x:ro"`, `"/cache"`, or the long form.
fn volume(v: &Value) -> Option<VolumeMount> {
    if let Value::Object(m) = v {
        let kind = match m.get("type").and_then(Value::as_str) {
            Some("bind") => MountKind::Bind,
            Some("tmpfs") => MountKind::Tmpfs,
            _ if m.get("source").is_none() => MountKind::Anonymous,
            _ => MountKind::Volume,
        };
        return Some(VolumeMount {
            kind,
            source: m.get("source").and_then(scalar),
            target: m.get("target").and_then(scalar)?,
            read_only: m.get("read_only").and_then(Value::as_bool).unwrap_or(false),
        });
    }
    let text = scalar(v)?;
    let parts: Vec<&str> = text.split(':').collect();
    let (source, target, mode) = match parts.as_slice() {
        [target] => (None, *target, None),
        [source, target] => (Some(*source), *target, None),
        [source, target, mode, ..] => (Some(*source), *target, Some(*mode)),
        [] => return None,
    };
    let kind = match source {
        None => MountKind::Anonymous,
        Some(s)
            if s.starts_with('.')
                || s.starts_with('/')
                || s.starts_with('~')
                || s.starts_with('$') =>
        {
            MountKind::Bind
        }
        Some(_) => MountKind::Volume,
    };
    Some(VolumeMount {
        kind,
        source: source.map(str::to_owned),
        target: target.to_owned(),
        read_only: mode.is_some_and(|m| m.split(',').any(|o| o == "ro")),
    })
}

fn healthcheck(keys: &mut Keys<'_>) -> Healthcheck {
    let mut out = Healthcheck {
        disabled: keys.bool("disable").unwrap_or(false),
        interval_s: keys.string("interval").as_deref().and_then(seconds),
        timeout_s: keys.string("timeout").as_deref().and_then(seconds),
        retries: keys
            .take("retries")
            .and_then(Value::as_u64)
            .and_then(|n| u32::try_from(n).ok()),
        start_period_s: keys.string("start_period").as_deref().and_then(seconds),
        ..Healthcheck::default()
    };
    let test = match keys.take("test") {
        Some(Value::Array(items)) => {
            let words: Vec<String> = items.iter().filter_map(scalar).collect();
            match words.split_first() {
                Some((first, rest)) if first == "CMD" => rest.to_vec(),
                Some((first, rest)) if first == "CMD-SHELL" => {
                    vec!["sh".into(), "-c".into(), rest.join(" ")]
                }
                Some((first, _)) if first == "NONE" => {
                    out.disabled = true;
                    Vec::new()
                }
                _ => words,
            }
        }
        Some(other) => scalar(other)
            .map(|s| vec!["sh".into(), "-c".into(), s])
            .unwrap_or_default(),
        None => Vec::new(),
    };
    out.test = test;
    out
}

fn restart(text: &str) -> Option<Restart> {
    Some(match text {
        "no" | "none" => Restart::No,
        "always" | "any" => Restart::Always,
        "on-failure" => Restart::OnFailure,
        "unless-stopped" => Restart::UnlessStopped,
        _ => return None,
    })
}

fn number(v: &Value) -> Option<f64> {
    match v {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.parse().ok(),
        _ => None,
    }
}

/// `1.5s`, `1m30s`, `2h`, `500ms` (rounded up to whole seconds), or plain seconds.
fn seconds(text: &str) -> Option<u32> {
    if let Ok(n) = text.parse::<u32>() {
        return Some(n);
    }
    let mut total_ms: u64 = 0;
    let mut number = String::new();
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c.is_ascii_digit() || c == '.' {
            number.push(c);
            continue;
        }
        let mut unit = c.to_string();
        if c == 'm' && chars.peek() == Some(&'s') {
            unit.push(chars.next()?);
        }
        let value: f64 = number.parse().ok()?;
        number.clear();
        let ms = match unit.as_str() {
            "h" => value * 3_600_000.0,
            "m" => value * 60_000.0,
            "s" => value * 1000.0,
            "ms" => value,
            "us" | "µs" => value / 1000.0,
            _ => return None,
        };
        #[allow(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "durations in a Compose file are small and never negative"
        )]
        {
            total_ms = total_ms.saturating_add(ms.ceil() as u64);
        }
    }
    if !number.is_empty() {
        return None;
    }
    u32::try_from(total_ms.div_ceil(1000)).ok()
}

/// `512m`, `1g`, `1.5GB`, `1024k`, `100b`, or plain bytes.
fn bytes(text: &str) -> Option<u64> {
    let lower = text.trim().to_ascii_lowercase();
    let lower = lower.trim_end_matches('b');
    let (number, unit) = lower
        .find(|c: char| !c.is_ascii_digit() && c != '.')
        .map_or((lower, ""), |i| lower.split_at(i));
    let value: f64 = number.parse().ok()?;
    let factor: f64 = match unit {
        "" => 1.0,
        "k" => 1024.0,
        "m" => 1024.0 * 1024.0,
        "g" => 1024.0 * 1024.0 * 1024.0,
        "t" => 1024.0 * 1024.0 * 1024.0 * 1024.0,
        _ => return None,
    };
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "sizes in a Compose file are positive and fit"
    )]
    Some((value * factor) as u64)
}

/// A Compose file for `services` (and their named volumes), as YAML that plain engine tools run
/// (spec 026: a node's running stack exported). The writer writes what [`Service`] holds;
/// [`read_yaml`] reads it back to the same services.
///
/// # Errors
/// A value YAML cannot hold (never for what [`Service`] holds).
pub fn write(name: Option<&str>, services: &[Service]) -> Result<String, ReadError> {
    let mut doc = Map::new();
    if let Some(name) = name {
        doc.insert("name".into(), Value::from(name));
    }
    let mut out = Map::new();
    let mut volumes = BTreeSet::new();
    for s in services {
        out.insert(s.name.clone(), service_doc(s, &mut volumes));
    }
    let mut out = Value::Object(out);
    escape(&mut out);
    doc.insert("services".into(), out);
    if !volumes.is_empty() {
        doc.insert(
            "volumes".into(),
            Value::Object(
                volumes
                    .into_iter()
                    .map(|v| (v, Value::Object(Map::new())))
                    .collect(),
            ),
        );
    }
    serde_norway::to_string(&Value::Object(doc)).map_err(|e| ReadError::Syntax(e.to_string()))
}

#[allow(
    clippy::too_many_lines,
    reason = "one key after another, as the reader reads them"
)]
fn service_doc(s: &Service, volumes: &mut BTreeSet<String>) -> Value {
    let mut m = Map::new();
    let mut put = |key: &str, value: Value| {
        m.insert(key.to_owned(), value);
    };
    if let Some(image) = &s.image {
        put("image", Value::from(image.clone()));
    }
    if let Some(entrypoint) = &s.entrypoint {
        put("entrypoint", serde_json::json!(entrypoint));
    }
    if let Some(command) = &s.command {
        put("command", serde_json::json!(command));
    }
    if !s.environment.is_empty() {
        put(
            "environment",
            Value::Object(
                s.environment
                    .iter()
                    .map(|(k, v)| (k.clone(), v.clone().map_or(Value::Null, Value::from)))
                    .collect(),
            ),
        );
    }
    if !s.ports.is_empty() {
        put(
            "ports",
            Value::Array(
                s.ports
                    .iter()
                    .map(|p| {
                        // A container range is the short form's: the long form's `target` is one
                        // port.
                        if p.target_last.is_some() {
                            return Value::from(short_port(p));
                        }
                        let mut port = Map::new();
                        port.insert("target".into(), Value::from(p.target));
                        if let Some(published) = p.published {
                            // A range as its text (`"8000-8010"`), which reads back the same.
                            let published = p.published_last.map_or_else(
                                || published.to_string(),
                                |last| format!("{published}-{last}"),
                            );
                            port.insert("published".into(), Value::from(published));
                        }
                        if let Some(ip) = &p.host_ip {
                            port.insert("host_ip".into(), Value::from(ip.clone()));
                        }
                        port.insert("protocol".into(), Value::from(p.protocol.clone()));
                        Value::Object(port)
                    })
                    .collect(),
            ),
        );
    }
    if !s.expose.is_empty() {
        put(
            "expose",
            Value::Array(
                s.expose
                    .iter()
                    .map(|p| Value::from(p.to_string()))
                    .collect(),
            ),
        );
    }
    if !s.volumes.is_empty() {
        let mounts: Vec<Value> = s
            .volumes
            .iter()
            .map(|v| {
                let mut mount = Map::new();
                let kind = match v.kind {
                    // An anonymous volume is a `volume` with no source.
                    MountKind::Volume | MountKind::Anonymous => "volume",
                    MountKind::Bind => "bind",
                    MountKind::Tmpfs => "tmpfs",
                };
                mount.insert("type".into(), Value::from(kind));
                if let Some(source) = &v.source {
                    if v.kind == MountKind::Volume {
                        volumes.insert(source.clone());
                    }
                    mount.insert("source".into(), Value::from(source.clone()));
                }
                mount.insert("target".into(), Value::from(v.target.clone()));
                if v.read_only {
                    mount.insert("read_only".into(), Value::from(true));
                }
                Value::Object(mount)
            })
            .collect();
        put("volumes", Value::Array(mounts));
    }
    if let Some(check) = &s.healthcheck {
        let mut h = Map::new();
        if check.disabled {
            h.insert("disable".into(), Value::from(true));
        } else {
            let mut test = vec![Value::from("CMD")];
            test.extend(check.test.iter().cloned().map(Value::from));
            h.insert("test".into(), Value::Array(test));
        }
        for (key, value) in [
            ("interval", check.interval_s),
            ("timeout", check.timeout_s),
            ("start_period", check.start_period_s),
        ] {
            if let Some(seconds) = value {
                h.insert(key.into(), Value::from(format!("{seconds}s")));
            }
        }
        if let Some(retries) = check.retries {
            h.insert("retries".into(), Value::from(retries));
        }
        put("healthcheck", Value::Object(h));
    }
    if !s.depends_on.is_empty() {
        put(
            "depends_on",
            Value::Object(
                s.depends_on
                    .iter()
                    .map(|d| {
                        let condition = match d.condition {
                            Condition::Started => "service_started",
                            Condition::Healthy => "service_healthy",
                            Condition::Completed => "service_completed_successfully",
                        };
                        (
                            d.service.clone(),
                            serde_json::json!({ "condition": condition }),
                        )
                    })
                    .collect(),
            ),
        );
    }
    let mut limits = Map::new();
    if let Some(cpus) = s.cpus {
        limits.insert("cpus".into(), Value::from(format!("{cpus}")));
    }
    if let Some(bytes) = s.memory_bytes {
        limits.insert("memory".into(), Value::from(bytes.to_string()));
    }
    let mut deploy = Map::new();
    if let Some(replicas) = s.replicas {
        deploy.insert("replicas".into(), Value::from(replicas));
    }
    if !limits.is_empty() {
        deploy.insert("resources".into(), serde_json::json!({ "limits": limits }));
    }
    if !deploy.is_empty() {
        put("deploy", Value::Object(deploy));
    }
    if let Some(restart) = s.restart {
        let policy = match restart {
            Restart::No => "no",
            Restart::Always => "always",
            Restart::OnFailure => "on-failure",
            Restart::UnlessStopped => "unless-stopped",
        };
        put("restart", Value::from(policy));
    }
    if let Some(build) = &s.build {
        let mut b = Map::new();
        b.insert("context".into(), Value::from(build.context.clone()));
        if let Some(dockerfile) = &build.dockerfile {
            b.insert("dockerfile".into(), Value::from(dockerfile.clone()));
        }
        if let Some(target) = &build.target {
            b.insert("target".into(), Value::from(target.clone()));
        }
        if !build.args.is_empty() {
            b.insert("args".into(), serde_json::json!(build.args));
        }
        put("build", Value::Object(b));
    }
    if !s.env_file.is_empty() {
        put("env_file", serde_json::json!(s.env_file));
    }
    for (key, value) in [
        ("user", &s.user),
        ("working_dir", &s.working_dir),
        ("stop_signal", &s.stop_signal),
        ("hostname", &s.hostname),
        ("container_name", &s.container_name),
    ] {
        if let Some(value) = value {
            put(key, Value::from(value.clone()));
        }
    }
    for (key, value) in [
        ("cap_add", &s.cap_add),
        ("cap_drop", &s.cap_drop),
        ("devices", &s.devices),
        ("tmpfs", &s.tmpfs),
        ("extra_hosts", &s.extra_hosts),
    ] {
        if !value.is_empty() {
            put(key, serde_json::json!(value));
        }
    }
    if !s.sysctls.is_empty() {
        put("sysctls", serde_json::json!(s.sysctls));
    }
    if !s.labels.is_empty() {
        put("labels", serde_json::json!(s.labels));
    }
    if !s.ulimits.is_empty() {
        put(
            "ulimits",
            Value::Object(
                s.ulimits
                    .iter()
                    .map(|(k, l)| {
                        (
                            k.clone(),
                            serde_json::json!({ "soft": l.soft, "hard": l.hard }),
                        )
                    })
                    .collect(),
            ),
        );
    }
    if let Some(bytes) = s.shm_size {
        put("shm_size", Value::from(bytes.to_string()));
    }
    if let Some(seconds) = s.stop_grace_period_s {
        put("stop_grace_period", Value::from(format!("{seconds}s")));
    }
    for (key, value) in [
        ("init", s.init),
        ("privileged", s.privileged),
        ("read_only", s.read_only),
    ] {
        if let Some(value) = value {
            put(key, Value::from(value));
        }
    }
    Value::Object(m)
}

#[cfg(test)]
mod ports_tests;
#[cfg(test)]
mod tests;
