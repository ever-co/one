//! A stack's services as a deploy reads them (spec 083 / H62): what each one runs, publishes,
//! mounts and names, and what it runs with (its dependencies' conditions, the ports it exposes, an
//! HTTP healthcheck's probe, its replicas, limits and restart policy), from a [`Compose`] already
//! read. Pure: it takes no values and holds none. A service's `environment` gives its names only,
//! never a value the file writes, and a build's arguments are left out (their values are the file's
//! text too). What a service declares that it does not carry (a command, `secrets`, a volume the
//! file configures, ...) is listed by key, never by value ([`StackService::not_carried`]). The
//! deploy flow reads a stack through it; the stack build (spec 032 / H11) can too, without the
//! deploy flow.

use std::collections::{BTreeMap, BTreeSet};

use serde::Serialize;

use super::{
    Compose, Dependency, Interpolated, MountKind, PortMapping, Restart, Service, VolumeMount,
};
use crate::Finding;

/// A stack, as a deploy reads it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Stack {
    /// Its services, in the file's order.
    pub services: Vec<StackService>,
    /// Its named volumes (top-level `volumes`).
    pub volumes: Vec<String>,
    /// What the reader did not map outside every service (`include`, another top-level key).
    pub findings: Vec<Finding>,
    /// Whether the file includes other Compose files (`include`), whose services it does not read.
    /// Not serialized: a reader of the stack that keeps its services says so.
    #[serde(skip)]
    pub include: bool,
}

/// One service of a stack.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct StackService {
    /// Its key under `services`.
    pub name: String,
    /// The image it runs, as written.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image: Option<String>,
    /// What it is built from.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub build: Option<StackBuild>,
    /// Its ports, after interpolation when the file was read with values.
    pub ports: Vec<PortMapping>,
    /// The variables its `ports` entries named, each with the source that gave it (never a
    /// value).
    pub port_variables: Vec<Interpolated>,
    /// Its `ports` entries written with a variable that gave no port, by key path: a finding at
    /// each says why. Not serialized: the findings say it.
    #[serde(skip)]
    pub unresolved_ports: BTreeSet<String>,
    /// What it mounts.
    pub volumes: Vec<VolumeMount>,
    /// How many mounts the file declares for it: those in `volumes` and those the reader could not
    /// read. Not serialized: a reader of the stack that keeps fewer says so.
    #[serde(skip)]
    pub volumes_declared: usize,
    /// How many `tmpfs` mounts the file declares for it, which it does not carry. Not serialized: a
    /// reader of the stack says so.
    #[serde(skip)]
    pub tmpfs_declared: usize,
    /// Whether it mounts other services' volumes (`volumes_from`), which it does not carry. Not
    /// serialized.
    #[serde(skip)]
    pub volumes_from: bool,
    /// Whether it extends another service (`extends`), which it does not apply. Not serialized.
    #[serde(skip)]
    pub extends: bool,
    /// Whether its image is kept as the file writes it because it interpolates (`${TAG}`), its `$$`
    /// escapes as written too; in any other image a `$` is a literal one, the file's `$$` read. Not
    /// serialized.
    #[serde(skip)]
    pub image_interpolates: bool,
    /// The services it starts after, each with when it counts as up (`service_started`,
    /// `service_healthy`, `service_completed_successfully`).
    pub depends_on: Vec<Dependency>,
    /// The names its `environment` sets: names only, never a value the file writes.
    pub environment: Vec<String>,
    /// The files it reads variables from (`env_file`), by name: never read here.
    pub env_files: Vec<String>,
    /// The container ports it exposes to the other services (`expose`).
    pub expose: Vec<u16>,
    /// What its healthcheck probes, when it is a bare fetch of the service itself
    /// ([`bare_fetch`]); a disabled one probes nothing.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub probe: Option<StackProbe>,
    /// How many replicas it runs (`deploy.replicas`, or `scale`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub replicas: Option<u32>,
    /// Its CPU limit in millicores (`deploy.resources.limits.cpus`, or `cpus`, times 1000,
    /// rounded); a share that is not a finite, non-negative number is `u64::MAX`, which no
    /// process takes.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cpu_millis: Option<u64>,
    /// Its memory limit in MiB, rounded up (`deploy.resources.limits.memory`, or `mem_limit`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory_mib: Option<u64>,
    /// Its restart policy (`restart`, or `deploy.restart_policy.condition`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub restart: Option<Restart>,
    /// The keys it declares that a stack does not carry, by name, never a value ([`not_carried`]):
    /// a deploy that reads the stack would run it without them.
    pub not_carried: Vec<&'static str>,
    /// What the reader did not map in it (`extends`, a key it does not read, a port it could not
    /// read). Not serialized: a reader of the stack says them in its own words, once (the deploy
    /// flow's `stack.*` findings), and a path here is the file's text as it is.
    #[serde(skip)]
    pub findings: Vec<Finding>,
}

/// What an HTTP healthcheck on a service probes: a port of the service and a path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct StackProbe {
    /// The service's port it fetches.
    pub port: u16,
    /// The path it fetches, without a query or a fragment, in the grammar a probe's path takes.
    pub path: String,
}

/// What a service is built from: the context and the Dockerfile, never a build argument.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct StackBuild {
    /// The build context.
    pub context: String,
    /// The Dockerfile, when the file names one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dockerfile: Option<String>,
}

/// The stack `compose` describes: each service with the findings and the port variables at it, and
/// the findings outside every service apart. A finding is the service's it was read in, never one
/// whose name its path starts with: `db`'s key `replica` is `db`'s, not the service `db.replica`'s.
/// A port variable and an entry with none are at `services.<name>.ports.<i>`, the service's own.
#[must_use]
pub fn stack(compose: &Compose) -> Stack {
    let at: BTreeMap<&str, usize> = compose
        .services
        .iter()
        .enumerate()
        .map(|(i, s)| (s.name.as_str(), i))
        .collect();
    let mut services: Vec<StackService> = compose
        .services
        .iter()
        .map(|s| service(s, compose))
        .collect();
    let mut owned = vec![false; compose.findings.len()];
    for (name, indexes) in &compose.owned {
        let Some(service) = at.get(name.as_str()).and_then(|i| services.get_mut(*i)) else {
            continue;
        };
        for &index in indexes {
            if let (Some(finding), Some(taken)) =
                (compose.findings.get(index), owned.get_mut(index))
            {
                service.findings.push(finding.clone());
                *taken = true;
            }
        }
    }
    let findings = compose
        .findings
        .iter()
        .zip(&owned)
        .filter(|(_, taken)| !**taken)
        .map(|(finding, _)| finding.clone())
        .collect();
    let entry_of = |path: &str| -> Option<usize> {
        let (name, _) = path.strip_prefix("services.")?.rsplit_once(".ports.")?;
        at.get(name).copied()
    };
    for variable in &compose.interpolated {
        if let Some(service) = entry_of(&variable.path).and_then(|i| services.get_mut(i)) {
            service.port_variables.push(variable.clone());
        }
    }
    for path in &compose.unresolved_ports {
        if let Some(service) = entry_of(path).and_then(|i| services.get_mut(i)) {
            service.unresolved_ports.insert(path.clone());
        }
    }
    Stack {
        services,
        volumes: compose.volumes.clone(),
        findings,
        include: compose.include,
    }
}

/// `s`, read in `compose`, as a deploy reads it: names, never a value.
fn service(s: &Service, compose: &Compose) -> StackService {
    StackService {
        name: s.name.clone(),
        image: s.image.clone(),
        build: s.build.as_ref().map(|b| StackBuild {
            context: b.context.clone(),
            dockerfile: b.dockerfile.clone(),
        }),
        ports: s.ports.clone(),
        port_variables: Vec::new(),
        unresolved_ports: BTreeSet::new(),
        volumes: s.volumes.clone(),
        volumes_declared: s.volumes.len() + s.volumes_unread,
        tmpfs_declared: s.tmpfs.len(),
        volumes_from: s.volumes_from,
        extends: s.extends,
        image_interpolates: compose.images_as_written.contains(&s.name),
        depends_on: s.depends_on.clone(),
        environment: s.environment.keys().cloned().collect(),
        env_files: s.env_file.clone(),
        expose: s.expose.clone(),
        probe: s
            .healthcheck
            .as_ref()
            .filter(|check| !check.disabled)
            .and_then(|check| bare_fetch(&check.test)),
        replicas: s.replicas,
        cpu_millis: s.cpus.map(millicores),
        memory_mib: s.memory_bytes.map(|bytes| bytes.div_ceil(1024 * 1024)),
        restart: s.restart,
        not_carried: not_carried(s, &compose.volumes_configured),
        findings: Vec::new(),
    }
}

/// The keys `s` declares that a stack does not carry, in this order: its `command` and
/// `entrypoint` (the file's text), a healthcheck that is not a bare fetch of the service
/// ([`bare_fetch`]), `user`, `working_dir`, `labels`, `cap_add`, `cap_drop`, `sysctls`,
/// `devices`, `shm_size`, `init: true`, `stop_signal`, `stop_grace_period`, `ulimits`,
/// `privileged: true`, `read_only: true`, `hostname`, `extra_hosts` and `container_name`, then the
/// keys the reader does not apply ([`Service::unapplied`]), then `volumes` when it mounts a
/// named volume the file makes other than a plain local one at its top level (`configured`). A
/// key that sets Compose's default (`privileged: false`) is not one.
fn not_carried(s: &Service, configured: &BTreeSet<String>) -> Vec<&'static str> {
    let healthcheck = s
        .healthcheck
        .as_ref()
        .is_some_and(|check| !check.disabled && bare_fetch(&check.test).is_none());
    let configured = s.volumes.iter().any(|mount| {
        mount.kind == MountKind::Volume
            && mount
                .source
                .as_ref()
                .is_some_and(|name| configured.contains(name))
    });
    let mut keys: Vec<&'static str> = [
        ("command", s.command.is_some()),
        ("entrypoint", s.entrypoint.is_some()),
        ("healthcheck", healthcheck),
        ("user", s.user.is_some()),
        ("working_dir", s.working_dir.is_some()),
        ("labels", !s.labels.is_empty()),
        ("cap_add", !s.cap_add.is_empty()),
        ("cap_drop", !s.cap_drop.is_empty()),
        ("sysctls", !s.sysctls.is_empty()),
        ("devices", !s.devices.is_empty()),
        ("shm_size", s.shm_size.is_some()),
        ("init", s.init == Some(true)),
        ("stop_signal", s.stop_signal.is_some()),
        ("stop_grace_period", s.stop_grace_period_s.is_some()),
        ("ulimits", !s.ulimits.is_empty()),
        ("privileged", s.privileged == Some(true)),
        ("read_only", s.read_only == Some(true)),
        ("hostname", s.hostname.is_some()),
        ("extra_hosts", !s.extra_hosts.is_empty()),
        ("container_name", s.container_name.is_some()),
    ]
    .into_iter()
    .filter_map(|(key, declared)| declared.then_some(key))
    .collect();
    keys.extend(&s.unapplied);
    if configured {
        keys.push("volumes");
    }
    keys
}

/// The longest path a probe takes from a healthcheck.
const PROBE_PATH_MAX: usize = 64;

/// The probe of a healthcheck that is a bare fetch of the service itself, and `None` for any other,
/// which is never rewritten into a probe. A bare fetch is one command: `curl` with `-f` (without
/// it, curl passes on any answer) and only `-s` and `-S` besides (or `--fail`, `--silent`,
/// `--show-error`; short ones alone or as one cluster, `-fsS`), or `wget` with only `-q`
/// (`--quiet`), `--spider`, `-nv` (`--no-verbose`) and `--tries=<n>`, `n` at least 1; and one URL,
/// `http://localhost[:<port>]<path>` or `127.0.0.1`, the port a number (80 when it names none), the
/// path in a probe's grammar (`/`, then letters, digits, `/`, `_`, `.`, `~` and `-`), with no `.`
/// or `..` segment, which curl would remove before sending, and at most [`PROBE_PATH_MAX`] bytes,
/// so with no query, fragment or credentials. In the shell form (`CMD-SHELL`, a string, `sh -c`),
/// it may end in `|| exit 1` and holds no other shell syntax. A header, credentials, a pipe, a
/// second command, a body check, another flag, tool or host each make it no bare fetch.
fn bare_fetch(test: &[String]) -> Option<StackProbe> {
    let words: Vec<&str> = match test {
        [shell, flag, script] if matches!(shell.as_str(), "sh" | "/bin/sh") && flag == "-c" => {
            shell_words(script)?
        }
        argv => argv.iter().map(String::as_str).collect(),
    };
    let (tool, rest) = words.split_first()?;
    if !matches!(*tool, "curl" | "wget") {
        return None;
    }
    let mut url = None;
    let mut fails = *tool == "wget";
    for word in rest {
        if word.starts_with("http://") {
            if url.replace(*word).is_some() {
                return None;
            }
            continue;
        }
        let cluster = word
            .strip_prefix('-')
            .filter(|c| !c.is_empty() && c.bytes().all(|b| matches!(b, b'f' | b's' | b'S')));
        match (*tool, *word, cluster) {
            ("curl", "--fail", _) => fails = true,
            ("curl", "--silent" | "--show-error", _)
            | ("wget", "-q" | "--quiet" | "--spider" | "-nv" | "--no-verbose", _) => {}
            ("wget", tries, _) if is_tries(tries) => {}
            ("curl", _, Some(cluster)) => fails |= cluster.contains('f'),
            _ => return None,
        }
    }
    let address = url?.strip_prefix("http://")?;
    let (authority, path) = address
        .find('/')
        .map_or((address, "/"), |at| address.split_at(at));
    let (host, port) = authority.split_once(':').unwrap_or((authority, "80"));
    let port = Some(port)
        .filter(|port| !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()))
        .and_then(|port| port.parse::<u16>().ok())
        .filter(|port| *port > 0)?;
    let grammar = path.len() <= PROBE_PATH_MAX
        && path.starts_with('/')
        && path
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'_' | b'.' | b'~' | b'-'))
        && path
            .split('/')
            .all(|segment| !matches!(segment, "." | ".."));
    (fails && matches!(host, "localhost" | "127.0.0.1") && grammar).then(|| StackProbe {
        port,
        path: path.to_owned(),
    })
}

/// Whether `word` is wget's `--tries=<n>` with `n` at least 1 (`0` retries for ever).
fn is_tries(word: &str) -> bool {
    word.strip_prefix("--tries=").is_some_and(|n| {
        !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()) && n.bytes().any(|b| b != b'0')
    })
}

/// The words of a shell command that is one command, optionally followed by `|| exit 1`, with no
/// other shell syntax: no pipe, `;`, `&`, redirection, substitution, variable, glob, escape or
/// comment. A word may be wrapped in one pair of quotes, and may hold `=` (`--tries=1`); an
/// assignment before the command makes its first word no tool. `None` otherwise.
fn shell_words(script: &str) -> Option<Vec<&str>> {
    let script = script.trim();
    let script = script
        .strip_suffix("exit 1")
        .map(str::trim_end)
        .and_then(|head| head.strip_suffix("||"))
        .map_or(script, str::trim_end);
    if script.bytes().any(|b| {
        matches!(
            b,
            b'|' | b'&'
                | b';'
                | b'<'
                | b'>'
                | b'$'
                | b'`'
                | b'('
                | b')'
                | b'{'
                | b'}'
                | b'['
                | b']'
                | b'*'
                | b'?'
                | b'!'
                | b'#'
                | b'\\'
        )
    }) {
        return None;
    }
    script
        .split_whitespace()
        .map(|word| {
            let bare = ['"', '\'']
                .iter()
                .find_map(|q| word.strip_prefix(*q)?.strip_suffix(*q))
                .unwrap_or(word);
            (!bare.contains(['"', '\''])).then_some(bare)
        })
        .collect()
}

/// `cpus` in millicores, rounded; a share that is not a finite, non-negative number is
/// `u64::MAX`, which no process takes (a plan blocks on it, never planning another).
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "a finite, non-negative share: `as` saturates one past what a u64 holds"
)]
fn millicores(cpus: f64) -> u64 {
    if cpus.is_finite() && cpus >= 0.0 {
        (cpus * 1000.0).round() as u64
    } else {
        u64::MAX
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::{StackBuild, stack};
    use crate::FindingKind;
    use crate::compose::{Source, Variables, read_yaml, read_yaml_asking, read_yaml_with};

    const FILE: &str = "\
include:
  - other.yaml
services:
  web:
    build:
      context: ./web
      dockerfile: Dockerfile.prod
      args:
        NPM_TOKEN: build-arg-literal-0x51
    ports:
      - \"${WEB_PORT:-8080}:3000\"
      - \"${ADMIN_IP}:9000:9000\"
    environment:
      NODE_ENV: environment-literal-0x52
      DATABASE_URL:
    env_file: web.env
    depends_on: [db]
    volumes:
      - uploads:/srv/uploads
  db:
    image: postgres:16
    environment:
      - POSTGRES_PASSWORD=list-literal-0x53
    volumes:
      - data:/var/lib/postgresql/data
    extends:
      service: base
    replica: 2
  db.replica:
    image: postgres:16
volumes:
  uploads:
  data:
";

    /// A stack reads as names: each service's image or build, its ports after interpolation with
    /// the source of each variable, its mounts, what it starts after, the names its environment
    /// sets and the files it reads, each finding at the service it is under and the rest apart;
    /// never a value the file writes, nor a build argument (spec 083, A-H62-6).
    #[test]
    fn a_stack_reads_as_names_never_as_the_files_values() {
        let variables = Variables {
            given: BTreeMap::from([("WEB_PORT".to_owned(), "9090".to_owned())]),
            ..Variables::default()
        };
        let compose = read_yaml_with(FILE, &variables).unwrap();
        let read = stack(&compose);
        let names: Vec<&str> = read.services.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["web", "db", "db.replica"]);
        let web = &read.services[0];
        assert_eq!(
            web.build,
            Some(StackBuild {
                context: "./web".into(),
                dockerfile: Some("Dockerfile.prod".into()),
            })
        );
        assert_eq!(web.image, None);
        let published: Vec<(Option<u16>, u16)> =
            web.ports.iter().map(|p| (p.published, p.target)).collect();
        assert_eq!(published, [(Some(9090), 3000), (None, 9000)]);
        let sources: Vec<(&str, Source)> = web
            .port_variables
            .iter()
            .map(|v| (v.variable.as_str(), v.source))
            .collect();
        assert_eq!(sources, [("WEB_PORT", Source::Given)]);
        assert_eq!(
            web.unresolved_ports.iter().collect::<Vec<_>>(),
            ["services.web.ports.1"]
        );
        assert!(read.services[1].unresolved_ports.is_empty());
        assert!(
            web.findings
                .iter()
                .any(|f| f.path == "services.web.ports.1" && f.message.contains("ADMIN_IP")),
            "{:?}",
            web.findings
        );
        assert_eq!(web.environment, ["DATABASE_URL", "NODE_ENV"]);
        assert_eq!(web.env_files, ["web.env"]);
        let after: Vec<&str> = web.depends_on.iter().map(|d| d.service.as_str()).collect();
        assert_eq!(after, ["db"]);
        assert_eq!(web.volumes[0].source.as_deref(), Some("uploads"));

        let db = &read.services[1];
        assert_eq!(db.image.as_deref(), Some("postgres:16"));
        assert_eq!(db.environment, ["POSTGRES_PASSWORD"]);
        assert!(
            db.findings
                .iter()
                .any(|f| f.path == "services.db.extends" && f.kind == FindingKind::Unsupported),
            "{:?}",
            db.findings
        );
        // `db.replica`'s name starts with `db.`: its findings are its own, `db`'s are `db`'s,
        // `db`'s key `replica` (`services.db.replica`, the other service's path too) included.
        assert!(
            db.findings
                .iter()
                .any(|f| f.path == "services.db.replica" && f.kind == FindingKind::Unsupported),
            "{:?}",
            db.findings
        );
        assert!(
            read.services[2].findings.is_empty(),
            "{:?}",
            read.services[2].findings
        );
        assert!(
            read.findings.iter().any(|f| f.path == "include"),
            "{:?}",
            read.findings
        );
        assert!(
            read.findings
                .iter()
                .all(|f| !f.path.starts_with("services."))
        );
        // As the reader lists them (by name).
        assert_eq!(read.volumes, ["data", "uploads"]);

        let wire = serde_json::to_string(&read).unwrap();
        for value in [
            "build-arg-literal-0x51",
            "environment-literal-0x52",
            "list-literal-0x53",
            "NPM_TOKEN",
        ] {
            assert!(!wire.contains(value), "{value} in {wire}");
        }
    }

    /// The variables a `ports` entry names are known before any value is given, so a caller asks
    /// for these alone and passes no other (spec 083): an environment's, an image's or a build's
    /// variable is not one, and `$$` writes a `$`.
    #[test]
    fn the_port_variables_are_known_without_values() {
        let file = "\
services:
  web:
    image: app:${TAG}
    ports:
      - \"${WEB_PORT:-8080}:3000\"
      - \"$$5:5\"
      - target: 9000
        published: ${ADMIN_PORT}
        host_ip: \"$ADMIN_IP\"
    environment:
      SECRET: ${SECRET}
  db:
    image: postgres:16
    ports: [\"${DB_PORT?set it}:5432\"]
";
        let compose = read_yaml(file).unwrap();
        let names: Vec<&str> = compose.port_variables.iter().map(String::as_str).collect();
        assert_eq!(names, ["ADMIN_IP", "ADMIN_PORT", "DB_PORT", "WEB_PORT"]);
        assert_eq!(
            read_yaml_with(file, &Variables::default())
                .unwrap()
                .port_variables,
            compose.port_variables
        );
    }

    /// A file read with the values asked for is parsed once. `ask` is given the names the `ports`
    /// entries take before any value is looked up, and its values read as the same values given.
    #[test]
    fn values_asked_for_read_as_values_given_with_the_file_parsed_once() {
        let values = || Variables {
            given: BTreeMap::from([("WEB_PORT".to_owned(), "9090".to_owned())]),
            ..Variables::default()
        };
        let mut asked = Vec::new();
        let read = read_yaml_asking(FILE, |names| {
            asked = names.iter().cloned().collect();
            values()
        })
        .unwrap();
        assert_eq!(asked, ["ADMIN_IP", "WEB_PORT"]);
        assert_eq!(read, read_yaml_with(FILE, &values()).unwrap());
    }

    /// A published range keeps its last port, in the short form and in the long form's text, and is
    /// written back as it was read.
    #[test]
    fn a_published_range_keeps_its_last_port() {
        let file = "services:\n  web:\n    image: x\n    ports:\n      - \"8000-8010:8000-8010\"\n      - target: 90\n        published: \"9000-9005\"\n      - \"7000:70\"\n      - \"7001-7001:71\"\n";
        let ports = |compose: &crate::compose::Compose| -> Vec<(Option<u16>, Option<u16>, u16)> {
            compose.services[0]
                .ports
                .iter()
                .map(|p| (p.published, p.published_last, p.target))
                .collect()
        };
        let compose = read_yaml(file).unwrap();
        assert_eq!(
            ports(&compose),
            [
                (Some(8000), Some(8010), 8000),
                (Some(9000), Some(9005), 90),
                (Some(7000), None, 70),
                (Some(7001), None, 71),
            ]
        );
        let written = crate::compose::write(None, &compose.services).unwrap();
        assert_eq!(ports(&read_yaml(&written).unwrap()), ports(&compose));
    }

    /// A container range keeps its last port too, published or not, and is written back as it was
    /// read (in the short form: the long form's `target` is one port), with a host address and no
    /// published port too. A one-port range and a single port have none.
    #[test]
    fn a_container_range_keeps_its_last_port() {
        let file = "services:\n  web:\n    image: x\n    ports:\n      - \"3000-3005\"\n      - \"8000-8010:8000-8010/udp\"\n      - \"[::1]:9000-9001:90-91\"\n      - \"4000-4000\"\n      - \"127.0.0.1::7000-7001\"\n      - target: 50\n        published: 5000\n";
        let ports = |compose: &crate::compose::Compose| -> Vec<(u16, Option<u16>, Option<u16>)> {
            compose.services[0]
                .ports
                .iter()
                .map(|p| (p.target, p.target_last, p.published))
                .collect()
        };
        let compose = read_yaml(file).unwrap();
        assert_eq!(
            ports(&compose),
            [
                (3000, Some(3005), None),
                (8000, Some(8010), Some(8000)),
                (90, Some(91), Some(9000)),
                (4000, None, None),
                (7000, Some(7001), None),
                (50, None, Some(5000)),
            ]
        );
        let written = crate::compose::write(None, &compose.services).unwrap();
        let again = read_yaml(&written).unwrap();
        assert_eq!(
            again.services[0].ports, compose.services[0].ports,
            "{written}"
        );
    }

    /// What a stack's service does not carry is counted, for a reader of the stack to say: its
    /// `tmpfs` mounts, `volumes_from` and `extends`, and the file's `include`. Whether an image is
    /// kept as written because it interpolates is carried too: an escaped `$${TAG}` reads as the
    /// literal `${TAG}`, which does not.
    #[test]
    fn what_a_stack_does_not_carry_is_counted() {
        let file = "\
include: [other.yaml]
services:
  web:
    image: example.com/app:${TAG}
    tmpfs: [/tmp, /run]
    volumes_from: [db]
    extends: {service: base}
  db:
    image: example.com/db:$${TAG}
    tmpfs: /tmp
";
        let read = stack(&read_yaml(file).unwrap());
        assert!(read.include);
        let carried: Vec<(&str, usize, bool, bool, bool)> = read
            .services
            .iter()
            .map(|s| {
                (
                    s.name.as_str(),
                    s.tmpfs_declared,
                    s.volumes_from,
                    s.extends,
                    s.image_interpolates,
                )
            })
            .collect();
        assert_eq!(
            carried,
            [("web", 2, true, true, true), ("db", 1, false, false, false)]
        );
        assert_eq!(
            read.services[1].image.as_deref(),
            Some("example.com/db:${TAG}")
        );
        let none = stack(&read_yaml("services:\n  web:\n    image: x\n").unwrap());
        assert!(!none.include);
        assert_eq!(
            none.services[0],
            crate::compose::StackService {
                name: "web".into(),
                image: Some("x".into()),
                ..crate::compose::StackService::default()
            }
        );
        // An image interpolates by its service, never by a key path that another service's key
        // also writes: `services.a.b.image` is `a`'s key `b` here, and `a.b`'s image is literal.
        let dotted = stack(
            &read_yaml(
                "services:\n  a:\n    image: x\n    b:\n      image: example.com/b:${TAG}\n  a.b:\n    image: example.com/ab:$${TAG}\n",
            )
            .unwrap(),
        );
        let interpolates: Vec<(&str, bool)> = dotted
            .services
            .iter()
            .map(|s| (s.name.as_str(), s.image_interpolates))
            .collect();
        assert_eq!(interpolates, [("a", false), ("a.b", false)]);
    }
}
