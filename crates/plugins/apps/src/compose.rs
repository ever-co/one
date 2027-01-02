//! Compose files as a manifest format (spec 026 / H05 decisions 17 and 18): `resources import`
//! takes a Compose file (its YAML text, or the document as JSON) and declares one `stack`
//! resource, a process per service. Compose is an import format, not a runtime: what runs is the
//! stack's workload, so it can run on a node or on Kubernetes alike.
//!
//! The file is read by `crates/formats::compose` (H37 extends that crate). Every key is accounted
//! for: mapped into the stack, or a note in the import's report (the reader's findings, the
//! source of each variable a port was read with, and the values the stack cannot take as they
//! are). Nothing is dropped silently.

use std::collections::BTreeMap;

use ever_one_formats::compose::{self, Compose, Condition, MountKind, Restart, Service};
use ever_one_resources_api::labels::Labels;
use ever_one_resources_api::manifests::{
    Declaration, DeclaredResource, ExistingResource, MANIFEST_LABEL, ManifestFormat,
};
use ever_one_resources_api::schema::Problem;
use serde_json::{Map, Value, json};

/// The environment an imported stack lives in (a Compose file names none).
const ENVIRONMENT: &str = "production";

/// The `compose` manifest format.
#[derive(Debug, Default)]
pub struct ComposeFormat;

impl ManifestFormat for ComposeFormat {
    fn id(&self) -> &'static str {
        "compose"
    }

    fn accepts(&self, doc: &Value) -> bool {
        match doc {
            // An App document (spec 089 / H68) may name services too; it is not a Compose file.
            Value::String(text) => {
                text.contains("services") && !text.lines().any(|l| l.trim_end() == "kind: app")
            }
            Value::Object(map) => {
                map.get("services").is_some_and(Value::is_object)
                    && !map.contains_key("schema_version")
            }
            _ => false,
        }
    }

    fn names_environments(&self) -> bool {
        false
    }

    fn declare(&self, doc: &Value) -> Result<Declaration, Vec<Problem>> {
        // Read with no values (an import has no `.env` to pass): a port written with a variable
        // and a default imports with the default, as Compose publishes it when the variable is
        // unset; one with none imports no port, and the report names it (spec 083).
        let none = compose::Variables::default();
        let read = match doc {
            Value::String(text) => compose::read_yaml_with(text, &none),
            other => compose::read_with(other, &none),
        }
        .map_err(|e| vec![Problem::new("", e.to_string())])?;
        declare(&read)
    }

    fn export(
        &self,
        _project: &str,
        _manifest: Option<&str>,
        _resources: &[ExistingResource],
    ) -> Result<Value, Vec<Problem>> {
        Err(vec![Problem::new(
            "",
            "a Compose file is imported, not exported here (a node exports a running stack, \
             spec 026)",
        )])
    }
}

/// The stack a Compose file declares, and its report.
///
/// # Errors
/// A file whose services all fail to map (nothing would run).
pub fn declare(file: &Compose) -> Result<Declaration, Vec<Problem>> {
    let name = file
        .name
        .as_deref()
        .and_then(name_of)
        .unwrap_or_else(|| "stack".to_owned());
    let manifest = format!("compose-{name}");
    let mut notes: Vec<String> = file
        .findings
        .iter()
        .map(|f| format!("{}: {}", f.path, f.message))
        .chain(
            file.interpolated
                .iter()
                .map(|i| format!("{}: `{}` from {}", i.path, i.variable, i.source.said())),
        )
        .collect();
    let names: BTreeMap<&str, String> = file
        .services
        .iter()
        .filter_map(|s| Some((s.name.as_str(), name_of(&s.name)?)))
        .collect();
    let mut volumes: Vec<String> = Vec::new();
    let mut processes = Vec::new();
    for service in &file.services {
        if let Some(process) = process(service, &names, &mut volumes, &mut notes) {
            processes.push(process);
        }
    }
    if processes.is_empty() {
        return Err(vec![Problem::new(
            "services",
            format!(
                "no service could be imported as a process: {}",
                notes.join("; ")
            ),
        )]);
    }
    let mut spec = json!({ "processes": processes });
    if !volumes.is_empty() {
        spec["volumes"] = Value::Array(volumes.iter().map(|v| json!({ "name": v })).collect());
    }
    let mut labels = Labels::new();
    labels.insert(MANIFEST_LABEL.to_owned(), manifest.clone());
    Ok(Declaration {
        manifest,
        environments: vec![ENVIRONMENT.to_owned()],
        resources: vec![DeclaredResource {
            environment: ENVIRONMENT.to_owned(),
            kind: "stack".into(),
            name,
            spec,
            labels,
        }],
        notes,
    })
}

/// A name as resources and processes take it (`[a-z][a-z0-9-]{0,40}`).
fn name_of(raw: &str) -> Option<String> {
    let mut out: String = raw
        .to_ascii_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .skip_while(|c| !c.is_ascii_lowercase())
        .take(41)
        .collect();
    while out.ends_with('-') {
        out.pop();
    }
    (!out.is_empty()).then_some(out)
}

/// A port's name.
fn port_name(port: u16) -> String {
    format!("p{port}")
}

/// A container path the kind takes.
fn path_ok(path: &str) -> bool {
    path.starts_with('/')
        && path.len() <= 512
        && path
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "/_.~-".contains(c))
}

/// An image reference as the kind takes it (`docker.io/library/mysql:8.0` for `mysql:8.0`).
fn image_of(image: &str) -> Option<String> {
    image
        .parse::<ever_one_image_registry_api::reference::Reference>()
        .ok()
        .map(|r| r.to_string())
}

#[allow(
    clippy::too_many_lines,
    reason = "one Compose key after another, as decision 17 lists them"
)]
fn process(
    s: &Service,
    names: &BTreeMap<&str, String>,
    volumes: &mut Vec<String>,
    notes: &mut Vec<String>,
) -> Option<Value> {
    let at = format!("services.{}", s.name);
    let mut note = |key: &str, message: &str| {
        notes.push(if key.is_empty() {
            format!("{at}: {message}")
        } else {
            format!("{at}.{key}: {message}")
        });
    };
    let Some(name) = names.get(s.name.as_str()).cloned() else {
        note(
            "",
            "the service's name cannot be a process name; it is left out",
        );
        return None;
    };
    let image = if let Some(image) = &s.image {
        let Some(image) = image_of(image) else {
            note(
                "image",
                "not an image reference (an interpolated one is resolved by spec H37); the service is left out",
            );
            return None;
        };
        image
    } else if s.build.is_some() {
        note(
            "build",
            "a stack runs images; a service built from source needs its image built first (spec H11); the service is left out",
        );
        return None;
    } else {
        note("", "a service without an image; it is left out");
        return None;
    };
    if s.image.is_some() && s.build.is_some() {
        note("build", "the image is used; the build is not run");
    }
    let mut p = Map::new();
    p.insert("name".into(), Value::from(name.clone()));
    p.insert("image".into(), Value::from(image));
    // Compose's entrypoint replaces the image's; its command, the arguments.
    if let Some(entrypoint) = &s.entrypoint {
        p.insert("command".into(), json!(entrypoint));
    }
    if let Some(command) = &s.command {
        p.insert("args".into(), json!(command));
    }
    let mut env = Map::new();
    for (key, value) in &s.environment {
        let valid = key
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
            && key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
            && key.len() <= 128;
        match value {
            _ if !valid => note(
                &format!("environment.{key}"),
                "not a variable name the platform takes; left out",
            ),
            None => note(
                &format!("environment.{key}"),
                "taken from the host's environment by Compose: set it as a variable of the environment (spec H09)",
            ),
            // (An interpolated value is the reader's finding: kept as written, spec H37.)
            Some(v) => {
                env.insert(key.clone(), Value::from(v.clone()));
            }
        }
    }
    if !env.is_empty() {
        p.insert("env".into(), Value::Object(env));
    }
    if !s.env_file.is_empty() {
        note(
            "env_file",
            "the file's variables are imported into the environment by spec H09's variables import",
        );
    }
    // Ports: reachable inside the environment; public only through a route or a TCP exposure.
    let mut ports: Vec<Value> = Vec::new();
    let mut add_port = |port: u16, protocol: &str| {
        if !ports.iter().any(|p| p["port"] == port) {
            ports.push(json!({ "name": port_name(port), "port": port, "protocol": protocol, "expose": "internal" }));
        }
    };
    for port in &s.ports {
        add_port(
            port.target,
            if port.protocol == "udp" { "udp" } else { "tcp" },
        );
    }
    for port in &s.expose {
        add_port(*port, "tcp");
    }
    if s.ports.iter().any(|p| p.published.is_some()) {
        note(
            "ports",
            "published host ports become ports reachable inside the environment; add a route or a TCP exposure to make one public (spec H06)",
        );
    }
    // Healthcheck: an HTTP check on the process itself becomes its readiness probe.
    if let Some(check) = &s.healthcheck
        && !check.disabled
    {
        match http_check(&check.test) {
            Some((port, path)) => {
                add_port(port, "tcp");
                p.insert(
                    "probes".into(),
                    json!({ "port": port_name(port), "readiness": path }),
                );
            }
            None => note(
                "healthcheck",
                "a command check has no HTTP equivalent here; the process has no readiness probe",
            ),
        }
    }
    if !ports.is_empty() {
        p.insert("ports".into(), Value::Array(ports));
    }
    // Volumes: named volumes become the stack's; host paths and anonymous volumes are noted.
    let mut mounts = Vec::new();
    let mut tmpfs = Vec::new();
    for (i, v) in s.volumes.iter().enumerate() {
        let key = format!("volumes.{i}");
        match v.kind {
            MountKind::Volume => match v.source.as_deref().and_then(name_of) {
                Some(volume) if path_ok(&v.target) => {
                    if !volumes.contains(&volume) {
                        volumes.push(volume.clone());
                    }
                    mounts.push(
                        json!({ "volume": volume, "path": v.target, "read_only": v.read_only }),
                    );
                }
                _ => note(
                    &key,
                    "not a volume name or a container path the platform takes; left out",
                ),
            },
            MountKind::Bind => note(
                &key,
                "a host path: a stack mounts volumes (copy the files into a volume, spec H13)",
            ),
            MountKind::Anonymous => note(
                &key,
                "an anonymous volume: name it to keep its data; left out",
            ),
            MountKind::Tmpfs if path_ok(&v.target) => {
                tmpfs.push(json!({ "path": v.target, "size_mib": 64 }));
            }
            MountKind::Tmpfs => note(&key, "not a container path the platform takes; left out"),
        }
    }
    if !mounts.is_empty() {
        p.insert("mounts".into(), Value::Array(mounts));
    }
    // Start order.
    let mut depends_on = Map::new();
    for dep in &s.depends_on {
        let Some(other) = names.get(dep.service.as_str()) else {
            note(
                &format!("depends_on.{}", dep.service),
                "not a service of this file; left out",
            );
            continue;
        };
        let condition = match dep.condition {
            Condition::Started => "started",
            Condition::Healthy => "healthy",
            Condition::Completed => {
                note(
                    &format!("depends_on.{}", dep.service),
                    "`service_completed_successfully`: waits until it has started (a one-shot service is a job, spec H19)",
                );
                "started"
            }
        };
        depends_on.insert(other.clone(), Value::from(condition));
    }
    if !depends_on.is_empty() {
        p.insert("depends_on".into(), Value::Object(depends_on));
    }
    if let Some(replicas) = s.replicas {
        p.insert("replicas".into(), Value::from(replicas));
    }
    if let Some(cpus) = s.cpus {
        #[allow(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "a CPU share in a Compose file is small and positive"
        )]
        p.insert(
            "cpu_millis".into(),
            Value::from((cpus * 1000.0).round() as u64),
        );
    }
    if let Some(bytes) = s.memory_bytes {
        p.insert(
            "memory_mib".into(),
            Value::from(bytes.div_ceil(1024 * 1024)),
        );
    }
    if let Some(restart) = s.restart {
        let policy = match restart {
            Restart::No => "never",
            Restart::Always | Restart::UnlessStopped => "always",
            Restart::OnFailure => "on-failure",
        };
        p.insert("restart".into(), Value::from(policy));
    }
    if let Some(user) = &s.user {
        p.insert("user".into(), Value::from(user.clone()));
    }
    if let Some(grace) = s.stop_grace_period_s {
        p.insert(
            "termination_grace_seconds".into(),
            Value::from(grace.min(3600)),
        );
    }
    if s.working_dir.is_some() {
        note("working_dir", "the image's working directory is used");
    }
    if !s.labels.is_empty() {
        note(
            "labels",
            "container labels are the target's own (decision 4); left out",
        );
    }
    if s.container_name.is_some() {
        note(
            "container_name",
            "the target names containers itself (decision 5)",
        );
    }
    if !s.cap_drop.is_empty() {
        note(
            "cap_drop",
            "every capability is dropped by default (decision 11)",
        );
    }
    let runtime = runtime(s, tmpfs, &mut note);
    if !runtime.is_empty() {
        p.insert("runtime".into(), Value::Object(runtime));
    }
    Some(Value::Object(p))
}

/// The runtime options (decision 11a) a service asks for, as the kind takes them.
#[allow(
    clippy::too_many_lines,
    reason = "one option after another, each checked as the kind's schema checks it"
)]
fn runtime(
    s: &Service,
    mut tmpfs: Vec<Value>,
    note: &mut impl FnMut(&str, &str),
) -> Map<String, Value> {
    let mut out = Map::new();
    let caps: Vec<String> = s
        .cap_add
        .iter()
        .map(|c| c.trim_start_matches("CAP_").to_ascii_uppercase())
        .filter(|c| !c.is_empty() && c.chars().all(|ch| ch.is_ascii_uppercase() || ch == '_'))
        .collect();
    if !caps.is_empty() {
        out.insert("cap_add".into(), json!(caps));
    }
    let allowed = [
        "net.",
        "kernel.shm",
        "kernel.msg",
        "kernel.sem",
        "fs.mqueue.",
        "kernel.domainname",
    ];
    let mut sysctls = Map::new();
    for (key, value) in &s.sysctls {
        if allowed.iter().any(|a| key.starts_with(a)) {
            sysctls.insert(key.clone(), Value::from(value.clone()));
        } else {
            note(
                &format!("sysctls.{key}"),
                "a host-wide setting a container may not change; left out",
            );
        }
    }
    if !sysctls.is_empty() {
        out.insert("sysctls".into(), Value::Object(sysctls));
    }
    let devices: Vec<&String> = s
        .devices
        .iter()
        .filter(|d| d.starts_with("/dev/"))
        .collect();
    if !devices.is_empty() {
        out.insert("devices".into(), json!(devices));
    }
    if devices.len() < s.devices.len() {
        note("devices", "a device that is not a /dev path; left out");
    }
    if let Some(shm) = s.shm_size {
        out.insert(
            "shm_mib".into(),
            Value::from(shm.div_ceil(1024 * 1024).max(1)),
        );
    }
    for (i, entry) in s.tmpfs.iter().enumerate() {
        let (path, options) = entry.split_once(':').unwrap_or((entry.as_str(), ""));
        if !path_ok(path) {
            note(
                &format!("tmpfs.{i}"),
                "not a container path the platform takes; left out",
            );
            continue;
        }
        let size = match options.split(',').find_map(|o| o.strip_prefix("size=")) {
            None => 64,
            Some(size) => tmpfs_mib(size).unwrap_or_else(|| {
                note(&format!("tmpfs.{i}"), "a size not read; it has 64 MiB");
                64
            }),
        };
        tmpfs.push(json!({ "path": path, "size_mib": size }));
    }
    if !tmpfs.is_empty() {
        out.insert("tmpfs".into(), Value::Array(tmpfs));
    }
    if let Some(init) = s.init {
        out.insert("init".into(), Value::from(init));
    }
    if let Some(signal) = &s.stop_signal {
        out.insert("stop_signal".into(), Value::from(signal.clone()));
    }
    if let Some(hostname) = &s.hostname {
        out.insert("hostname".into(), Value::from(hostname.clone()));
    }
    let hosts: Vec<&String> = s
        .extra_hosts
        .iter()
        .filter(|h| {
            h.split_once(':').is_some_and(|(name, ip)| {
                !name.is_empty()
                    && !ip.is_empty()
                    && ip
                        .chars()
                        .all(|c| c.is_ascii_hexdigit() || c == ':' || c == '.')
            })
        })
        .collect();
    if !hosts.is_empty() {
        out.insert("extra_hosts".into(), json!(hosts));
    }
    if hosts.len() < s.extra_hosts.len() {
        note(
            "extra_hosts",
            "an entry that is not `host:address` (such as `host-gateway`); left out",
        );
    }
    let known = [
        "core", "cpu", "fsize", "locks", "memlock", "msgqueue", "nice", "nofile", "nproc", "stack",
    ];
    let mut ulimits = Map::new();
    for (name, limit) in &s.ulimits {
        if known.contains(&name.as_str()) {
            ulimits.insert(
                name.clone(),
                json!({ "soft": limit.soft, "hard": limit.hard }),
            );
        } else {
            note(
                &format!("ulimits.{name}"),
                "not a limit the platform sets; left out",
            );
        }
    }
    if !ulimits.is_empty() {
        out.insert("ulimits".into(), Value::Object(ulimits));
    }
    if s.read_only == Some(true) {
        out.insert("read_only_root".into(), Value::from(true));
    }
    if s.privileged == Some(true) {
        out.insert("privileged".into(), Value::from(true));
    }
    out
}

/// A tmpfs `size=` option (`64m`, `1g`, `65536k`, bytes) in MiB, at least one.
fn tmpfs_mib(size: &str) -> Option<u64> {
    let size = size.trim().to_ascii_lowercase();
    let (n, factor) = match size.chars().last() {
        Some('k') => (&size[..size.len() - 1], 1024),
        Some('m') => (&size[..size.len() - 1], 1024 * 1024),
        Some('g') => (&size[..size.len() - 1], 1024 * 1024 * 1024),
        _ => (size.as_str(), 1),
    };
    let bytes = n.parse::<u64>().ok()?.checked_mul(factor)?;
    Some(bytes.div_ceil(1024 * 1024).max(1))
}

/// The port and path of an HTTP check on the process itself (`curl … http://localhost:8080/x`).
fn http_check(test: &[String]) -> Option<(u16, String)> {
    let joined = test.join(" ");
    let start = joined.find("http://")?;
    let url = joined[start + "http://".len()..]
        .split(|c: char| c.is_whitespace() || c == '"' || c == '\'')
        .next()?;
    let (host_port, path) = url
        .split_once('/')
        .map_or((url, "/".to_owned()), |(h, p)| (h, format!("/{p}")));
    let (host, port) = host_port
        .split_once(':')
        .map_or((host_port, "80"), |(h, p)| (h, p));
    if !matches!(host, "localhost" | "127.0.0.1" | "0.0.0.0") {
        return None;
    }
    let path: String = path.split(['?', '#']).next().unwrap_or("/").to_owned();
    if !path_ok(&path) {
        return None;
    }
    Some((port.parse().ok()?, path))
}

#[cfg(test)]
mod tests;
