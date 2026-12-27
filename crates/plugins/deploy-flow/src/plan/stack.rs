//! A stack's resource (spec 083 / H62): one resource of H05's kind `stack`,
//! planned from the services its detection kept and built by H11's stack strategy, which
//! reads the stack file at build time, builds each service that has a `build` and pins the image
//! of each other one.
//!
//! Each kept service is a process of its own name, with its container ports and the ports it
//! exposes, its named volumes' mounts, its dependencies with when each counts as up, a
//! healthcheck that is a bare fetch of itself as its readiness probe, its
//! replicas, its CPU and memory limits and its restart policy, as the Compose importer maps them; a
//! service with no build runs its image. Only the primary has a route. What the kind cannot hold is
//! a blocker of the plan, never dropped quietly: a service the file declares and the detection did
//! not keep (its record: the stack strategy reads the file whole, so a stack is
//! never deployed in part), other Compose files the file includes and values the detection's budget
//! left out, a service whose name is not a process name, an image that is not one
//! the kind reads or the stack build parses, that the detection
//! did not keep or that takes a variable, which the
//! stack strategy refuses even beside a build, an image a service runs by tag
//! from a host the workspace has no registry connection for (the stack build pins a tag to a
//! digest through that registry only, and a deploy runs an image by digest only), an image with a
//! tag beside its digest, a build the detection did not keep (its context or Dockerfile is not a
//! path in the repository, the allow-list: the stack strategy would still read it from the
//! file), a service with nothing to run, a service that extends another, more ports, mounts or
//! dependencies than a process takes (a range counted before it is expanded) or a count past the
//! kind's, ranges of different lengths, any mount that is not a named volume, `tmpfs` mounts and
//! `volumes_from` included ("stack volumes are not supported yet"), and a named volume the file
//! makes other than a plain local one at its top level, so that a service never loses its data; a
//! dependency that waits for another to complete, a healthcheck that is not a bare fetch of the
//! service, a command or an entrypoint (the file's text: not planned yet), a value the
//! reader cannot read (`restart: on-failure:3`, an `expose` range), another name or a fixed
//! address on a network, a link under another name, and every other key the stack does not carry
//! (`secrets`, `configs`, `network_mode`, `profiles`, `user`, `privileged`, the limits,
//! protections and runtime a deploy would loosen, …: the detection's `not_carried`); a primary
//! with no TCP route, and a port the file binds to a host address that no one asked for; a
//! detection an older version stored without these fields. What the plan leaves to the person is
//! said: the size a named volume is planned at, a published port with no route, a route that makes
//! a port public that the file binds to a host address, the names a service's `environment` sets
//! with no variable, an `env_file` a deploy does not read, `labels` (the route replaces any routing
//! they describe), the services that set no `restart`, the processes whose healthcheck is mapped to
//! a probe, which reaches the process at its own address, not at `localhost` (said once, of
//! processes only), and an image run by tag from a host whose registry lookup failed, which the
//! plan counts as connected.
//! Only names and counts reach the plan, a probe's path in the kind's path grammar (no `@`, `:`,
//! `?` or `%`) and the registry host of an image run by tag: never another value of the
//! file.

use std::collections::{BTreeMap, BTreeSet};

use ever_one_image_registry_api::Reference;
use ever_one_preflight_api::{Finding, Next};

use crate::detect::stack::{
    BUILD_DROPPED, EXTENDS_DROPPED, IMAGE_DROPPED, INCLUDE_DROPPED, MOUNT_DROPPED,
    SERVICES_DROPPED, TMPFS_DROPPED, VALUES_DROPPED, VOLUMES_FROM_DROPPED,
};
use serde_json::{Value, json};

/// The size a stack's named volume is planned at, in MiB: Compose gives none, so it is the volumes
/// plugin's default (`DEFAULT_SIZE_GIB`, 1 GiB, H13). The plan says so before create; a later edit
/// of the resource changes it.
pub(crate) const VOLUME_SIZE_MIB: u64 = 1024;
/// The most ports a process of the kind takes: a range counts each of its ports, and the ports a
/// service exposes and its probe's count too.
const PORTS_MAX: usize = 32;
/// The most replicas a process of the kind runs.
const REPLICAS_MAX: u64 = 1000;
/// The most millicores of CPU a process of the kind takes.
const CPU_MILLIS_MAX: u64 = 1_024_000;
/// The most MiB of memory a process of the kind takes.
const MEMORY_MIB_MAX: u64 = 4_194_304;
/// Why a healthcheck the kind cannot hold blocks the plan.
const HEALTHCHECK_FIX: &str = "The service's healthcheck is not a bare fetch of the service \
     itself, the only check a process holds: one `curl -f` (with only `-s` and `-S` besides) or \
     `wget` (with only `-q`, `--spider`, `-nv` and `--tries=<n>`) of \
     `http://localhost:<port>/<path>` or `http://127.0.0.1:<port>/<path>`, a path of at most 64 \
     characters with no query and no `.` or `..` segment, optionally followed by `|| exit 1`. A header, credentials, a pipe, a second command, a body check or \
     another tool checks what a probe does not, so a deploy would run the service unchecked, and \
     a service that waits for it to be healthy would wait for nothing. Write it as a bare fetch, \
     or disable it (`disable: true`).";
/// The longest probe path the plan takes from a healthcheck.
const PROBE_PATH_MAX: usize = 64;
/// The most mounts a process of the kind takes.
const MOUNTS_MAX: usize = 32;
/// The most processes a process of the kind depends on.
const DEPENDS_MAX: usize = 32;
/// The most names a finding lists, then how many more.
const LISTED_MAX: usize = 8;
/// The check the plan's own stack findings belong to.
const CHECK: &str = "plan";

/// A stack's resource spec, without its source (the plan adds the Git source as for an app), and
/// what stops or notes its plan.
pub(crate) struct Mapped {
    /// `processes`, `volumes` (when any), `routes` (when the primary has a port) and `build`.
    pub(crate) spec: Value,
    /// The plan's `stack.*` findings: blockers for what the kind cannot hold, warnings and notes
    /// for what the person is left to give or to know.
    pub(crate) findings: Vec<Finding>,
}

/// What the workspace answered for the hosts of [`pulled_hosts`].
#[derive(Debug, Default, Clone)]
pub(crate) struct Registries {
    /// The hosts the workspace has a registry connection for: the stack build pins a tag of
    /// theirs to a digest through it.
    pub(crate) connected: BTreeSet<String>,
    /// The hosts whose lookup failed. A tag of theirs is planned as if the host were connected,
    /// so a passing failure does not block a plan, and a warning says it was not checked.
    pub(crate) unchecked: BTreeSet<String>,
}

/// The stack of `detection` (a detection document of kind `stack`) as one resource of kind
/// `stack`. `given` is the names the plan's variables give (the detected ones it plans and the
/// person's own), so a service's `environment` name among them is not said. `registries` is what
/// the workspace answered for the hosts of [`pulled_hosts`]: the stack build pins an image run by
/// tag through a registry connection for its host, and keeps the tag of any other host, which no
/// deploy runs, so that service blocks and, as any service that blocks, is not planned. A host
/// whose lookup failed counts as connected, with a warning. The plan maps a stack once, for its
/// spec and its findings.
pub(crate) fn mapped(
    detection: &Value,
    given: &BTreeSet<String>,
    registries: &Registries,
) -> Mapped {
    let mut build = json!({ "strategy": "stack" });
    if let Some(file) = detection["stack_file"].as_str() {
        build["compose_file"] = json!(file);
    }
    // A detection stored by an older version may have no services or no
    // `not_carried`: the plan cannot say what such a stack runs.
    let Some(services) = detection["services"]
        .as_array()
        .filter(|services| services.iter().all(|s| s["not_carried"].is_array()))
    else {
        return Mapped {
            spec: json!({ "processes": [], "build": build }),
            findings: vec![Finding::blocker(
                CHECK,
                "stack.detect_again",
                "services",
                "The stack's detection is from before this plan reads what each service runs \
                 with (its services, or what the stack does not carry), so the plan cannot say \
                 what the stack runs: detect the repository again.",
            )],
        };
    };
    let primary = detection["primary"].as_str();
    let asked = detection["port"]
        .as_u64()
        .and_then(|p| u16::try_from(p).ok());
    let route = primary
        .and_then(|p| services.iter().find(|s| s["name"] == p))
        .and_then(|s| route_port(s, asked));
    // A port the file binds to a host address becomes public only when it is asked.
    let host_only = asked.is_none() && route.is_some_and(|r| r.host.is_some());
    let routed_port = route.filter(|_| !host_only).map(|r| r.port);
    let processes_named: BTreeSet<&str> = services
        .iter()
        .filter_map(|s| s["name"].as_str())
        .filter(|n| is_name(n))
        .collect();
    let mut out = Out {
        images_dropped: recorded(detection, IMAGE_DROPPED),
        builds_dropped: recorded(detection, BUILD_DROPPED),
        mounts_dropped: recorded(detection, MOUNT_DROPPED),
        tmpfs_dropped: recorded(detection, TMPFS_DROPPED),
        volumes_from_dropped: recorded(detection, VOLUMES_FROM_DROPPED),
        extends_dropped: recorded(detection, EXTENDS_DROPPED),
        registries: registries.clone(),
        ..Out::default()
    };
    let mut processes = Vec::new();
    let mut primary_planned = false;
    for service in services {
        let Some(name) = service["name"].as_str() else {
            continue;
        };
        let is_primary = Some(name) == primary;
        let routed = if is_primary { routed_port } else { None };
        if let Some(process) = out.process(service, name, routed, &processes_named) {
            primary_planned |= is_primary;
            processes.push(process);
        }
    }
    if let Some(primary) = primary.filter(|_| primary_planned) {
        out.route(primary, route, host_only);
    }
    out.file(detection);
    let mut spec = json!({ "processes": processes });
    out.volumes_into(&mut spec);
    if let (Some(primary), Some(port)) = (primary, routed_port)
        && primary_planned
    {
        spec["routes"] =
            json!([{ "name": "web", "process": primary, "port": port_name(port, "tcp") }]);
    }
    spec["build"] = build;
    if out.unrouted_count > 0 {
        out.findings.push(Finding::info(
            CHECK,
            "stack.port_not_routed",
            "routes",
            format!(
                "Only the primary's port has a route: {} stay reachable inside the stack only \
                 (published ports of other services, or other ports of the primary). A route of \
                 their own waits for per-service domains.",
                listed_of(&out.unrouted, out.unrouted_count)
            ),
        ));
    }
    out.unset(given);
    out.healthcheck_probe();
    out.restart_default();
    Mapped {
        spec,
        findings: out.findings,
    }
}

/// The subjects of `detection`'s records of `code`: what the file declares and the detection
/// does not keep whole, whatever
/// left it out (a path not in the repository, a text not kept, a cap, the budget, the reader).
/// By service: an image at `services.<name>.image`, a build at `services.<name>.build`, mounts
/// at `services.<name>.volumes`, `tmpfs` mounts at `services.<name>.tmpfs`, `volumes_from` and
/// `extends` at `services.<name>`; of the file, services at `services`, `include` at `include`
/// and the values its budget left out at `stack`. What reaches the plan lacks
/// them while the stack file still has them, which the stack strategy reads. The detection never
/// cuts these records, so a plan sees each.
fn recorded(detection: &Value, code: &str) -> BTreeSet<String> {
    detection["findings"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|f| f["code"] == code)
        .filter_map(|f| f["subject"].as_str())
        .map(str::to_owned)
        .collect()
}

/// What [`mapped`] gathers across the services.
#[derive(Default)]
struct Out {
    /// The images the detection did not keep, by subject ([`recorded`]).
    images_dropped: BTreeSet<String>,
    /// The builds the detection did not keep, by subject ([`recorded`]).
    builds_dropped: BTreeSet<String>,
    /// The services' mounts the detection did not keep, by subject ([`recorded`]).
    mounts_dropped: BTreeSet<String>,
    /// The services' `tmpfs` mounts, which the detection does not keep, by subject.
    tmpfs_dropped: BTreeSet<String>,
    /// The services that mount other services' volumes (`volumes_from`), by subject.
    volumes_from_dropped: BTreeSet<String>,
    /// The services that extend another (`extends`), by subject.
    extends_dropped: BTreeSet<String>,
    /// The named volumes the processes mount, in the order of their first mount.
    volumes: Vec<String>,
    /// The first [`LISTED_MAX`] published ports with no route, as `service published→target`.
    unrouted: Vec<String>,
    /// How many published ports have no route ([`Out::unrouted`] lists the first).
    unrouted_count: usize,
    /// The names the services' `environment` sets, each once.
    environment: BTreeSet<String>,
    /// The processes whose service sets no `restart`.
    restart_default: Vec<String>,
    /// The processes whose healthcheck is their readiness probe: a service that
    /// blocks is none.
    probed: Vec<String>,
    /// What the workspace answered for the hosts of [`pulled_hosts`].
    registries: Registries,
    /// The findings so far.
    findings: Vec<Finding>,
}

impl Out {
    /// The named volumes the processes mount, into `spec` at the size it plans them at, said.
    fn volumes_into(&mut self, spec: &mut Value) {
        if self.volumes.is_empty() {
            return;
        }
        let volumes: Vec<Value> = self
            .volumes
            .iter()
            .map(|v| json!({ "name": v, "kind": "named", "size_mib": VOLUME_SIZE_MIB }))
            .collect();
        spec["volumes"] = json!(volumes);
        self.findings.push(Finding::info(
            CHECK,
            "stack.volume_size",
            "volumes",
            format!(
                "The stack's named volumes ({}) are planned at {VOLUME_SIZE_MIB} MiB each, the \
                 volumes' default: Compose gives no size. A later edit of the resource changes it.",
                listed(&self.volumes)
            ),
        ));
    }

    /// The process of `service` (named `name`), its route on the container port `routed`; `None`
    /// with a blocker when the kind cannot hold it. `processes` are the services that are
    /// processes, which a dependency must name.
    fn process(
        &mut self,
        service: &Value,
        name: &str,
        routed: Option<u16>,
        processes: &BTreeSet<&str>,
    ) -> Option<Value> {
        let at = format!("services.{name}");
        self.environment.extend(
            service["environment"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(str::to_owned),
        );
        let files = service["env_files"].as_array().map_or(0, Vec::len);
        if files > 0 {
            self.findings.push(
                Finding::warning(
                    CHECK,
                    "stack.env_file",
                    format!("{at}.env_file"),
                    format!(
                        "The service reads {files} `env_file`s, which a deploy does not read: give \
                         their variables with `variables`, or the service runs without them."
                    ),
                )
                .with_next(Next::SetVariable),
            );
        }
        if !is_name(name) {
            self.blocker(
                "stack.service_name",
                &at,
                "The service's name is not a process name (a lowercase letter, then lowercase \
                 letters, digits and `-`, at most 41 characters), and the stack strategy builds \
                 each service as the process of its own name: rename the service.",
            );
            return None;
        }
        let mut process = json!({ "name": name });
        let blocked_before = self.findings.len();
        self.runs(service, &at, &mut process);
        if self.extends_dropped.contains(&at) {
            self.blocker(
                "stack.extends_unsupported",
                &at,
                "The service extends another (`extends`), which the detection does not apply, \
                 and the stack strategy reads the file whole: a deploy would run the service with \
                 what the plan never showed. Write the service in full, without `extends`.",
            );
        }
        self.not_carried(service, &at);
        let probe = self.probe(service, &at);
        if let Some(ports) = self.ports(service, &at, name, routed, probe.as_ref().map(|p| p.0))
            && !ports.is_empty()
        {
            process["ports"] = json!(ports);
        }
        if let Some((port, path)) = probe {
            process["probes"] = json!({ "port": port_name(port, "tcp"), "readiness": path });
        }
        let mounted = self.mounts(service, &at);
        if let Some((mounts, _)) = &mounted
            && !mounts.is_empty()
        {
            process["mounts"] = json!(mounts);
        }
        self.depends(service, &at, name, processes, &mut process);
        self.limits(service, &at, &mut process);
        let planned = self.findings[blocked_before..]
            .iter()
            .all(|f| !f.is_blocker());
        if planned && service["restart"].is_null() {
            self.restart_default.push(name.to_owned());
        }
        if planned && process.get("probes").is_some() {
            self.probed.push(name.to_owned());
        }
        // Only a process's named volumes are the stack's: a service that blocks plans none.
        if planned && let Some((_, named)) = mounted {
            for source in named {
                if !self.volumes.iter().any(|v| v == source) {
                    self.volumes.push(source.to_owned());
                }
            }
        }
        planned.then_some(process)
    }

    /// The dependencies of `service` (at `at`, named `name`) on other processes (`processes`),
    /// into `process`, each with when it counts as up: `service_healthy`
    /// waits for the other to be healthy, and a process cannot wait for another to complete (a
    /// blocker at `depends_on`), nor for more than [`DEPENDS_MAX`].
    fn depends(
        &mut self,
        service: &Value,
        at: &str,
        name: &str,
        processes: &BTreeSet<&str>,
        process: &mut Value,
    ) {
        let mut depends: BTreeMap<&str, &str> = BTreeMap::new();
        let mut completed = 0usize;
        for dependency in service["depends_on"].as_array().into_iter().flatten() {
            let Some(other) = dependency["service"].as_str() else {
                continue;
            };
            if !processes.contains(other) || other == name {
                continue;
            }
            match dependency["condition"].as_str() {
                Some("healthy") => {
                    depends.insert(other, "healthy");
                }
                Some("completed") => completed += 1,
                _ => {
                    depends.insert(other, "started");
                }
            }
        }
        if completed > 0 {
            self.blocker(
                "stack.depends_on_unsupported",
                &format!("{at}.depends_on"),
                &format!(
                    "The service waits for {completed} services to complete \
                     (`service_completed_successfully`), and a process waits only for another to \
                     start or to be healthy: it would start at once, and a one-shot service would \
                     run as a long-running one. A one-shot service is a job, which a stack does \
                     not plan yet: leave the condition out, or the service."
                ),
            );
        }
        if depends.len() > DEPENDS_MAX {
            self.blocker(
                "stack.depends_on",
                &format!("{at}.depends_on"),
                &format!(
                    "The service depends on {} services, and a process waits for at most \
                     {DEPENDS_MAX}: depend on fewer.",
                    depends.len()
                ),
            );
        } else if !depends.is_empty() {
            process["depends_on"] = json!(depends);
        }
    }

    /// What `service` runs, into `process`: its image as the kind reads it, unless it has a build
    /// (the stack strategy builds it); a blocker for an image or a build the detection did not
    /// keep (their records; the stack
    /// strategy would still read them from the file, even beside the other), an image that takes
    /// a variable (even beside a build), an image the stack build does not parse or the kind does
    /// not read (a tag beside a digest is told to drop the tag), an image it runs by
    /// tag from a host the workspace has no registry connection for (the stack build pins a tag
    /// through that registry only, and a deploy runs an image by digest only:
    /// [`Out::pulled`]), or nothing to run. A service whose image alone was not kept is not said
    /// twice.
    ///
    /// The image is never interpolated here: H11's stack strategy reads
    /// the file as written and refuses an image that takes a variable, with or without a build
    /// (`interpolates its image`), so a plan that resolved one would show what no build runs. An
    /// image the detection keeps holds a `$` only as a variable,
    /// and what reaches the spec is checked as the kind reads it ([`normalized`]).
    fn runs(&mut self, service: &Value, at: &str, process: &mut Value) {
        let image_at = format!("{at}.image");
        let image_dropped = self.images_dropped.contains(&image_at);
        if image_dropped {
            self.blocker(
                "stack.image_unsupported",
                &image_at,
                "The detection did not keep the service's image (its findings say why: most often \
                 a variable's default, or an image that is not a reference), and the stack \
                 strategy reads it from the file: write the image in full, with no default.",
            );
        }
        let image = service["image"].as_str();
        let interpolates = image.is_some_and(|image| image.contains('$'));
        if interpolates {
            self.blocker(
                "stack.image_unsupported",
                &image_at,
                "The service's image takes a variable (`${…}` or `$NAME`), and the stack strategy \
                 reads the stack file as written: it refuses an image it would have to \
                 interpolate, with or without a build. Write the image in full (a registry and a \
                 repository, then a tag or a digest).",
            );
        }
        let build_at = format!("{at}.build");
        match (&service["build"], image) {
            _ if self.builds_dropped.contains(&build_at) => self.blocker(
                "stack.build_unsupported",
                &build_at,
                "The detection did not keep the service's build (its findings say why: most \
                 often a context or Dockerfile that is not a path in this repository), and the \
                 stack strategy builds each service from the file. A stack is built from the \
                 repository's directories: give one as the context.",
            ),
            (Value::Object(_), _) => {}
            _ if interpolates => {}
            // The stack build reads the image with the registries contract's parser, and what it
            // refuses fails the build. The detection keeps only
            // an image that parser reads, so this holds the plan to it without leaning on that.
            // The parser's reason repeats the part it refused, which may be a credential
            // (`…:1@<token>`), so the refusal is said without it, as the detection's is.
            (_, Some(image)) => match image.parse::<Reference>() {
                Err(_) => self.blocker(
                    "stack.image_unsupported",
                    &image_at,
                    "The service's image is not an image reference the stack build reads, and it \
                     is not repeated here, since a part of it may be a credential: write the image \
                     in full (a registry and a repository in lowercase, then a tag or a digest).",
                ),
                Ok(reference) => self.pulled(image, &reference, &image_at, process),
            },
            _ if image_dropped => {}
            _ => self.blocker(
                "stack.nothing_to_run",
                at,
                "The service keeps neither an image nor a build (the file gives none, or the \
                 detection did not keep it: its findings say why), so no process can run it: \
                 give it one.",
            ),
        }
    }

    /// The image a service with no build runs, `image` as the file writes it and `reference` as
    /// the stack build reads it, into `process` as the kind reads it ([`normalized`]). It blocks
    /// when the kind does not read it, or when it is run by tag from a host the workspace has no
    /// registry connection for, since nothing then pins the tag; the host is the
    /// build's ([`Reference::registry`]). A host whose lookup failed is planned as
    /// connected, with a warning.
    fn pulled(&mut self, image: &str, reference: &Reference, image_at: &str, process: &mut Value) {
        match normalized(image) {
            Some(image) if image.contains('@') => process["image"] = json!(image),
            Some(image) => {
                let host = reference.registry();
                if self.registries.unchecked.contains(host) {
                    self.findings.push(Finding::warning(
                        CHECK,
                        "stack.registry_unchecked",
                        image_at,
                        format!(
                            "The service runs its image by tag, and the plan could not check \
                             whether the workspace has a registry connection for `{host}` (the \
                             lookup failed), so it plans the image as if it had one. The stack \
                             build pins a tag to a digest only through such a connection: without \
                             one it keeps the tag, and the deploy fails at the release, since a \
                             deploy runs an image by digest only. Plan again to check it, or pin \
                             the image by digest (`registry/repository@sha256:<digest>`)."
                        ),
                    ));
                } else if !self.registries.connected.contains(host) {
                    self.blocker(
                        "stack.image_not_digest",
                        image_at,
                        &format!(
                            "The service runs its image by tag, and the workspace has no \
                             registry connection for `{host}`: nothing pins the tag to a digest, \
                             and a deploy runs an image by digest only, so it could not run the \
                             service. Pin the image by digest \
                             (`registry/repository@sha256:<digest>`), connect a registry for \
                             `{host}`, or give the service a build."
                        ),
                    );
                }
                process["image"] = json!(image);
            }
            None if tag_beside_digest(image) => self.blocker(
                "stack.image_unsupported",
                image_at,
                "The service's image names a tag beside its digest \
                 (`repository:tag@sha256:<digest>`, the form pinning tools write), and the kind \
                 reads the digest alone: drop the tag and keep the digest \
                 (`registry/repository@sha256:<digest>`).",
            ),
            None => self.blocker(
                "stack.image_unsupported",
                image_at,
                "The service's image is not a reference the stack can run (a registry and a \
                 repository in lowercase, then a tag or a digest): write the image in full.",
            ),
        }
    }

    /// The file's own blockers: services the detection did not keep (their record), other Compose
    /// files the file includes and values the detection's budget left out (a port, a dependency, a
    /// key not carried, any of which changes what runs). The stack strategy reads the file whole,
    /// so a stack is never deployed in part.
    fn file(&mut self, detection: &Value) {
        if !recorded(detection, VALUES_DROPPED).is_empty() {
            self.blocker(
                "stack.values_unsupported",
                "stack",
                "The stack file is too large for the detection to keep whole (its findings say \
                 how many values it left out: ports, dependencies, what a service runs with), \
                 and the stack strategy reads the file whole: a deploy could run what the plan \
                 never showed. Write a smaller stack file.",
            );
        }
        if !recorded(detection, SERVICES_DROPPED).is_empty() {
            self.blocker(
                "stack.service_unsupported",
                "services",
                "The detection did not keep some of the services the stack file declares (its \
                 findings say how many and why), and the stack strategy reads the file whole: a \
                 stack is never deployed in part. Write each service so the detection keeps it \
                 (a name Compose reads, at most 64 services).",
            );
        }
        if !recorded(detection, INCLUDE_DROPPED).is_empty() {
            self.blocker(
                "stack.include_unsupported",
                "include",
                "The stack file includes other Compose files (`include`), whose services the \
                 detection does not read, and the stack strategy reads the file whole: a deploy \
                 would run services the plan never showed. Write them in the stack file.",
            );
        }
    }

    /// The names the services' `environment` sets that no variable of the plan gives (`given`),
    /// said once: a deploy sets none of the file's values.
    fn unset(&mut self, given: &BTreeSet<String>) {
        let unset: Vec<String> = self
            .environment
            .iter()
            .filter(|n| !given.contains(*n))
            .cloned()
            .collect();
        if !unset.is_empty() {
            self.findings.push(
                Finding::warning(
                    CHECK,
                    "stack.environment",
                    "environment",
                    format!(
                        "The services' `environment` sets {}, which no variable of the plan \
                         gives: a deploy sets none of the file's values. Give each one with \
                         `variables`, or the services run without them.",
                        listed(&unset)
                    ),
                )
                .with_next(Next::SetVariable),
            );
        }
    }

    /// The processes whose healthcheck is their readiness probe, said once (only processes, so a
    /// service that blocks is not said). The probe reaches the process at its own address and sends
    /// that address as `Host`, where the file's check runs against `localhost`: an info, since most
    /// services listen on every interface.
    fn healthcheck_probe(&mut self) {
        if self.probed.is_empty() {
            return;
        }
        self.findings.push(Finding::info(
            CHECK,
            "stack.healthcheck_probe",
            "services",
            format!(
                "The healthchecks of {} are their readiness probes, which reach the process at \
                 its own address, not at `localhost`, and send that address as `Host`: such a \
                 service must listen on every interface and answer that `Host`, or it never \
                 becomes ready.",
                listed(&self.probed)
            ),
        ));
    }

    /// The processes whose service sets no `restart`, said once: the kind restarts a process
    /// always, where Compose leaves it stopped. An info, since
    /// blocking would refuse almost every file.
    fn restart_default(&mut self) {
        if self.restart_default.is_empty() {
            return;
        }
        self.findings.push(Finding::info(
            CHECK,
            "stack.restart_default",
            "services",
            format!(
                "{} set no `restart`: the kind restarts a process always, where Compose leaves it \
                 stopped (`no`), so a service that runs once and exits runs again. Set `restart` \
                 on such a service (`on-failure` or `no`).",
                listed(&self.restart_default)
            ),
        ));
    }

    /// The container ports of `service` (at `at`, named `name`), each once by port and protocol:
    /// the routed one public, every other internal (reachable inside the stack), then the ports it
    /// exposes and its probe's (`probed`), internal. Each published port that is not the route is
    /// noted. `None` with a blocker for more ports than a process takes, counted before a range is
    /// expanded so a range of every port is never expanded, and for a
    /// published range and a container range of different lengths, which Compose refuses.
    fn ports(
        &mut self,
        service: &Value,
        at: &str,
        name: &str,
        routed: Option<u16>,
        probed: Option<u16>,
    ) -> Option<Vec<Value>> {
        let key = format!("{at}.ports");
        let mut seen = BTreeSet::new();
        let mut out = Vec::new();
        let mut count = 0usize;
        let mut refused = false;
        for mapping in service["ports"].as_array().into_iter().flatten() {
            let Some(first) = port_of(&mapping["target"]) else {
                continue;
            };
            let last = port_of(&mapping["target_last"]).unwrap_or(first).max(first);
            count = count.saturating_add(usize::from(last - first) + 1);
            if count > PORTS_MAX {
                self.too_many_ports(&key);
                return None;
            }
            let protocol = mapping["protocol"].as_str().unwrap_or("tcp");
            let protocol = if protocol == "udp" { "udp" } else { "tcp" };
            let published = port_of(&mapping["published"])
                .map(|p| (p, port_of(&mapping["published_last"]).unwrap_or(p).max(p)));
            if let Some((p, p_last)) = published
                && last > first
                && p_last - p != last - first
            {
                self.blocker(
                    "stack.port_ranges",
                    &key,
                    &format!(
                        "The service publishes `{}:{}`: a published range and a container range \
                         of different lengths, which Compose refuses (each published port goes to \
                         its own container port). Publish ranges of one length, or to one \
                         container port.",
                        span(p, p_last),
                        span(first, last)
                    ),
                );
                refused = true;
                continue;
            }
            for port in first..=last {
                let is_route = protocol == "tcp" && routed == Some(port);
                if let Some((p, _)) = published
                    && !is_route
                {
                    self.unrouted(|| format!("{name} {}→{port}", p.saturating_add(port - first)));
                }
                port_entry(&mut seen, &mut out, port, protocol, is_route);
            }
        }
        let internal = service["expose"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(port_of)
            .chain(probed);
        for port in internal {
            if seen.contains(&(port, "tcp")) {
                continue;
            }
            count += 1;
            if count > PORTS_MAX {
                self.too_many_ports(&key);
                return None;
            }
            port_entry(&mut seen, &mut out, port, "tcp", false);
        }
        (!refused).then_some(out)
    }

    /// The blocker of a service at `key` with more ports than a process takes.
    fn too_many_ports(&mut self, key: &str) {
        self.blocker(
            "stack.ports",
            key,
            &format!(
                "The service has more than {PORTS_MAX} container ports (a range counts each of \
                 its ports, and the ports it exposes and its healthcheck's count too), and a \
                 process takes at most {PORTS_MAX}: publish fewer."
            ),
        );
    }

    /// Notes a published port with no route: the first [`LISTED_MAX`] by `said`, every one by
    /// count.
    fn unrouted(&mut self, said: impl FnOnce() -> String) {
        if self.unrouted.len() < LISTED_MAX {
            self.unrouted.push(said());
        }
        self.unrouted_count += 1;
    }

    /// The route's own findings, once the primary (`primary`) is a process: no TCP route to it
    /// (a primary chosen through a UDP port, or a range that maps the port asked to none) blocks
    /// and asks for a port; a route to a port the file binds to a host address blocks and asks for
    /// it when no port was asked (`host_only`), and is said when it was, since the route makes it
    /// public.
    fn route(&mut self, primary: &str, route: Option<Route<'_>>, host_only: bool) {
        let at = format!("services.{primary}.ports");
        match route {
            None => self.findings.push(
                Finding::blocker(
                    CHECK,
                    "stack.no_route",
                    &at,
                    "The primary has no TCP port a route can reach (it publishes a UDP port, or \
                     a range that takes the port asked maps it to no container port), so the \
                     stack would get no address: choose a port its TCP ports take with `port`.",
                )
                .with_next(Next::PickPort),
            ),
            Some(Route {
                host: Some(host), ..
            }) if host_only => self.findings.push(
                Finding::blocker(
                    CHECK,
                    "stack.port_host_only",
                    &at,
                    format!(
                        "The primary publishes its port on {}, and a route would make it public \
                         on the stack's address: ask for that port with `port` to route it \
                         anyway, or choose another.",
                        bound(host)
                    ),
                )
                .with_next(Next::PickPort),
            ),
            Some(Route {
                host: Some(host), ..
            }) => self.findings.push(Finding::warning(
                CHECK,
                "stack.port_made_public",
                &at,
                format!(
                    "The file publishes the port asked on {}, and its route makes it public on \
                     the stack's address.",
                    bound(host)
                ),
            )),
            Some(_) => {}
        }
    }

    /// The keys `service` (at `at`) declares that the stack does not carry (the detection's
    /// `not_carried`), each a blocker at its key ([`not_carried_fix`]), but `labels`: a warning,
    /// since labels change no process and the stack's route replaces any routing they describe.
    fn not_carried(&mut self, service: &Value, at: &str) {
        let keys = service["not_carried"].as_array().into_iter().flatten();
        for key in keys.filter_map(Value::as_str) {
            if key.is_empty()
                || key.len() > 48
                || !key
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b == b'_' || b == b'.')
            {
                self.blocker(
                    "stack.key_unsupported",
                    at,
                    "The service declares a key the stack does not carry: a deploy would run it \
                     without that. Leave the key out.",
                );
                continue;
            }
            let subject = format!("{at}.{key}");
            if key == "labels" {
                self.findings.push(Finding::warning(
                    CHECK,
                    "stack.labels_ignored",
                    &subject,
                    "The service's `labels` are not applied: labels change no process, and the \
                     platform's route to the stack replaces any routing they describe.",
                ));
                continue;
            }
            let (code, fix) = not_carried_fix(key);
            self.blocker(code, &subject, &fix);
        }
    }

    /// The probe of `service` (at `at`): its HTTP healthcheck's port and path, as the detection
    /// keeps them. One whose path the kind does not read blocks at its `healthcheck`.
    fn probe(&mut self, service: &Value, at: &str) -> Option<(u16, String)> {
        let probe = &service["probe"];
        if probe.is_null() {
            return None;
        }
        let path = probe["path"].as_str().filter(|path| {
            path.len() <= PROBE_PATH_MAX
                && is_path(path)
                && path
                    .split('/')
                    .all(|segment| !matches!(segment, "." | ".."))
        });
        if let (Some(port), Some(path)) = (port_of(&probe["port"]), path) {
            return Some((port, path.to_owned()));
        }
        self.blocker(
            "stack.healthcheck_unsupported",
            &format!("{at}.healthcheck"),
            HEALTHCHECK_FIX,
        );
        None
    }

    /// What `service` (at `at`) runs with, into `process`: its replicas, its
    /// CPU and memory limits, each a blocker at its key past what a process takes, and its
    /// restart policy as the kind words it (`no` is `never`, `unless-stopped` is `always`).
    fn limits(&mut self, service: &Value, at: &str, process: &mut Value) {
        for (field, key, max, what) in [
            ("replicas", "deploy.replicas", REPLICAS_MAX, "replicas"),
            (
                "cpu_millis",
                "deploy.resources.limits.cpus",
                CPU_MILLIS_MAX,
                "millicores of CPU",
            ),
            (
                "memory_mib",
                "deploy.resources.limits.memory",
                MEMORY_MIB_MAX,
                "MiB of memory",
            ),
        ] {
            let Some(value) = service[field].as_u64() else {
                continue;
            };
            if value <= max {
                process[field] = json!(value);
            } else {
                self.blocker(
                    "stack.limit_unsupported",
                    &format!("{at}.{key}"),
                    &format!(
                        "The service asks for {value} {what}, and a process takes at most {max}: \
                         ask for fewer."
                    ),
                );
            }
        }
        let restart = match service["restart"].as_str() {
            Some("no") => "never",
            Some("always" | "unless_stopped") => "always",
            Some("on_failure") => "on-failure",
            _ => return,
        };
        process["restart"] = json!(restart);
    }

    /// The mounts of `service`: each named volume where the service mounts it, the volume planned
    /// once for the stack. Any other mount (a bind mount, an anonymous volume, a tmpfs), a mount
    /// the detection did not keep (its record, [`recorded`]), `tmpfs` mounts or `volumes_from`
    /// (their records), a volume name or a path the kind
    /// does not read, or more mounts than a process takes is a blocker, and `None`: then none of
    /// the service's volumes is planned. With the mounts, the named volumes they mount, which the
    /// stack plans once the service is a process.
    fn mounts<'a>(&mut self, service: &'a Value, at: &str) -> Option<(Vec<Value>, Vec<&'a str>)> {
        let list = service["volumes"].as_array().map_or(&[][..], Vec::as_slice);
        let (mut other, mut unread) = (0, 0);
        let (mut mounts, mut named) = (Vec::new(), Vec::new());
        for mount in list {
            let source = mount["source"].as_str().unwrap_or_default();
            let target = mount["target"].as_str().unwrap_or_default();
            if mount["kind"] != "volume" {
                other += 1;
            } else if !is_name(source) || !is_path(target) {
                unread += 1;
            } else {
                let mut entry = json!({ "volume": source, "path": target });
                if mount["read_only"] == Value::Bool(true) {
                    entry["read_only"] = json!(true);
                }
                mounts.push(entry);
                named.push(source);
            }
        }
        let key = format!("{at}.volumes");
        let before = self.findings.len();
        if self.mounts_dropped.contains(&key) {
            self.blocker(
                "stack.volume_unsupported",
                &key,
                "The detection did not keep some of the mounts the service declares (its \
                 findings say how many and why), and the stack strategy reads them from the \
                 file: a service must not lose its data quietly. Write each mount so the \
                 detection keeps it.",
            );
        }
        let tmpfs = format!("{at}.tmpfs");
        if self.tmpfs_dropped.contains(&tmpfs) {
            self.blocker(
                "stack.volume_unsupported",
                &tmpfs,
                "The service mounts `tmpfs`, which the detection does not keep: stack volumes are \
                 not supported yet, and a deploy would run the service without them. Leave the \
                 `tmpfs` mounts out, or mount a named volume (`name:/path`).",
            );
        }
        if self.volumes_from_dropped.contains(at) {
            self.blocker(
                "stack.volume_unsupported",
                at,
                "The service mounts other services' volumes (`volumes_from`), which the \
                 detection does not keep: stack volumes are not supported yet, and a service must \
                 not lose its data quietly. Mount each named volume itself (`name:/path`).",
            );
        }
        if other > 0 {
            self.blocker(
                "stack.volume_unsupported",
                &key,
                &format!(
                    "{other} of the service's mounts are not a named volume (a bind mount, an \
                     anonymous volume or a tmpfs): stack volumes are not supported yet, and a \
                     service must not lose its data quietly. Mount a named volume (`name:/path`)."
                ),
            );
        }
        if unread > 0 {
            self.blocker(
                "stack.volume_unsupported",
                &key,
                &format!(
                    "{unread} of the service's named volumes have a name that is not a volume \
                     name (a lowercase letter, then lowercase letters, digits and `-`, at most 41 \
                     characters) or a path with characters a mount does not take: rename them."
                ),
            );
        }
        if mounts.len() > MOUNTS_MAX {
            self.blocker(
                "stack.volume_unsupported",
                &key,
                &format!(
                    "The service has {} mounts, and a process takes at most {MOUNTS_MAX}: mount \
                     fewer.",
                    mounts.len()
                ),
            );
        }
        // A service whose mounts block plans none of its volumes.
        (self.findings.len() == before).then_some((mounts, named))
    }

    /// Adds a blocker of the plan at `subject`.
    fn blocker(&mut self, code: &str, subject: &str, fix: &str) {
        self.findings
            .push(Finding::blocker(CHECK, code, subject, fix));
    }
}

/// The code and the fix of a key a service declares that the stack does not carry, a blocker
/// ([`Out::not_carried`]): a command or an entrypoint is the file's text, which the plan never
/// takes (not planned yet); a healthcheck that is not a bare fetch of the
/// service; the mounts of a named volume the file makes other than a plain local one at its top
/// level; a value the reader cannot read ([`unreadable_fix`]); a
/// limit or a protection a deploy would loosen ([`loosened_fix`]); another name or a fixed
/// address on a network, or a link under another name; every other key, a deploy would
/// run the service without.
fn not_carried_fix(key: &str) -> (&'static str, String) {
    if let Some(fix) = unreadable_fix(key) {
        return ("stack.value_unreadable", fix);
    }
    if let Some(fix) = loosened_fix(key) {
        return ("stack.key_unsupported", fix);
    }
    let fix = |text: &str| ("stack.key_unsupported", text.to_owned());
    match key {
        "command" | "entrypoint" => (
            "stack.command_unsupported",
            format!(
                "The service sets its `{key}`: a command from the file is not planned yet (it is \
                 the file's text, which a plan never takes), so the process would run its image's \
                 own. Leave `{key}` out, or build an image that runs it."
            ),
        ),
        "healthcheck" => ("stack.healthcheck_unsupported", HEALTHCHECK_FIX.to_owned()),
        "volumes" => (
            "stack.volume_unsupported",
            "A named volume the service mounts is configured at the file's top level in a way the \
             stack does not apply. With `external: true` it is a volume made outside the file, \
             which a deploy would not mount: it would make a new, empty volume in its place. With \
             a `driver` other than `local`, or `driver_opts`, its data lives where the file says, \
             and a deploy would make a plain volume instead. Leave the configuration out, and move \
             the data into the stack's volume after its first deploy."
                .to_owned(),
        ),
        "secrets" | "configs" => fix(&format!(
            "The service mounts Compose `{key}`, which the stack does not mount yet: a deploy \
             would run it without those files. Leave `{key}` out, and give their values as \
             variables."
        )),
        "profiles" => fix(
            "The service has `profiles`: Compose starts it only when one of them is asked, and a \
             deploy would start it with every other service. Leave the service or its `profiles` \
             out.",
        ),
        "network_mode" => fix(
            "The service sets `network_mode`, and a process runs on its environment's network: a \
             deploy would run it without that mode. Leave `network_mode` out.",
        ),
        "networks" => fix(
            "The service's `networks` give it another name or a fixed address (`aliases`, \
             `ipv4_address`, `ipv6_address` or `link_local_ips`), which the stack does not carry: \
             its processes share one network and reach each other by service name only, so a \
             service that uses that name or address would not find it. Use the service's own \
             name, and leave those out.",
        ),
        "links" => fix(
            "The service's `links` name another service under another name (`db:database`), \
             which the stack does not carry: its processes reach each other by service name only, \
             so the name the link gives would not resolve. Use the service's own name, and leave \
             the alias out.",
        ),
        _ => fix(&format!(
            "The service sets `{key}`, which the stack does not carry yet: a deploy would run it \
             without that. Leave `{key}` out."
        )),
    }
}

/// The fix of a limit or a protection the stack does not carry, which a deploy would loosen if it
/// dropped it (`stack.key_unsupported`), and `None` for any other key: a CPU or process limit or
/// a retry count; a CPU weight, a swap, disk or storage limit or
/// a custom security profile (`security_opt`); another runtime (`runtime`).
fn loosened_fix(key: &str) -> Option<String> {
    Some(match key {
        "cpu_quota" | "cpu_period" | "cpuset" | "cpu_count" | "cpu_percent" => format!(
            "The service sets `{key}`, a CPU limit the stack does not carry yet: a deploy would \
             run it with no CPU cap. Leave `{key}` out, and set `cpus` (or \
             `deploy.resources.limits.cpus`) instead."
        ),
        "cpu_shares" => "The service sets `cpu_shares`, its weight for CPU against the other \
             processes, which the stack does not carry yet: a deploy would run it at the default \
             weight, so a service weighted low would take CPU from the others. Leave \
             `cpu_shares` out, and set `cpus` (or `deploy.resources.limits.cpus`) to cap it \
             instead."
            .to_owned(),
        "memswap_limit" => "The service limits its memory and swap together (`memswap_limit`), \
             which the stack does not carry yet: a deploy would run it with no swap limit. Leave \
             `memswap_limit` out, and set `mem_limit` (or `deploy.resources.limits.memory`) \
             instead."
            .to_owned(),
        "blkio_config" => "The service limits or weights its disk reads and writes \
             (`blkio_config`), which the stack does not carry yet: a deploy would run it with no \
             disk limit. Leave `blkio_config` out."
            .to_owned(),
        "storage_opt" => "The service sets storage options (`storage_opt`, such as the size of \
             its writable layer), which the stack does not carry yet: a deploy would run it with \
             no storage limit. Leave `storage_opt` out."
            .to_owned(),
        "security_opt" => "The service sets `security_opt`. A deploy runs every process with \
             `no-new-privileges` and the default seccomp profile already, but does not carry a \
             custom profile or label the service names (`seccomp=<file>`, another security \
             profile, a `label`): it would run without it. Leave `security_opt` out if it asks \
             only for those defaults, or if the service is safe to run under them."
            .to_owned(),
        "runtime" => "The service runs under another container runtime (`runtime`, such as a \
             sandboxing one), which the stack does not carry yet: a deploy would run it under \
             the platform's own runtime, without the isolation that runtime adds. Leave \
             `runtime` out only if the service is safe to run without that isolation."
            .to_owned(),
        "pids_limit" | "deploy.resources.limits.pids" => format!(
            "The service limits how many processes it runs (`{key}`), which the stack does not \
             carry yet: a deploy would run it under the platform's own process limit, which may \
             be higher. Leave `{key}` out."
        ),
        "deploy.restart_policy.max_attempts" => "The service restarts at most a number of times \
             (`deploy.restart_policy.max_attempts`), which the stack does not carry: a deploy \
             would restart it for ever. Leave `max_attempts` out, or set `restart: \"no\"` if it \
             must not run again."
            .to_owned(),
        _ => return None,
    })
}

/// The fix of a key whose value the reader cannot read (`stack.value_unreadable`), and `None` for
/// any other key.
fn unreadable_fix(key: &str) -> Option<String> {
    Some(match key {
        "restart" => "The service's `restart` is not one the plan reads (`no`, `always`, \
             `on-failure` or `unless-stopped`; a retry count such as `on-failure:3` is not \
             carried), so a deploy would restart it as the kind does by default, always. Write \
             one of those."
            .to_owned(),
        "deploy.restart_policy.condition" => "The service's `deploy.restart_policy.condition` is \
             not one the plan reads (`none`, `on-failure` or `any`), so a deploy would restart it \
             as the kind does by default, always. Write one of those."
            .to_owned(),
        "expose" => "The service exposes a port the plan cannot read (a range such as \
             `3000-3005`, or not a port), so a deploy would not open it inside the stack. Expose \
             each port on its own."
            .to_owned(),
        "scale"
        | "deploy.replicas"
        | "cpus"
        | "mem_limit"
        | "deploy.resources.limits.cpus"
        | "deploy.resources.limits.memory" => format!(
            "The service's `{key}` is not a value the plan reads (a count, a number of CPUs or a \
             size such as `512m`), so a deploy would run it with the kind's default. Write it as \
             one."
        ),
        _ => return None,
    })
}

/// Where a port bound to `host` is published, said: the unspecified addresses (`0.0.0.0`, `::`)
/// are every interface of the host, any other a host address only.
fn bound(host: &str) -> String {
    if matches!(host, "0.0.0.0" | "::") {
        format!("every interface of its host ({host}, Compose's default written out)")
    } else {
        format!("the host address {host} only")
    }
}

/// The container port a route to the primary reaches, and the host address the file binds the
/// mapping it takes to, if any.
#[derive(Clone, Copy)]
struct Route<'a> {
    /// The container port.
    port: u16,
    /// The mapping's host address (`127.0.0.1` in `127.0.0.1:8081:8080`).
    host: Option<&'a str>,
}

/// The route `service` (the primary) gets: for the port asked, the container port a mapping
/// publishes it to (each port of a container range to its own, checked: one past the range is
/// none; a published range to one container port goes to that one), else the one it listens on;
/// with none asked, the first it publishes, else its first. TCP ports only: `None` when no TCP
/// mapping takes it.
fn route_port<'a>(service: &'a Value, asked: Option<u16>) -> Option<Route<'a>> {
    let tcp: Vec<&'a Value> = service["ports"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|m| m["protocol"].as_str().unwrap_or("tcp") == "tcp")
        .collect();
    let range = |m: &Value, first: &str, last: &str| {
        port_of(&m[first]).map(|a| (a, port_of(&m[last]).unwrap_or(a).max(a)))
    };
    let host = |m: &'a Value| m["host_ip"].as_str();
    if let Some(asked) = asked {
        // The mapping that publishes the port asked decides, even when it maps it to no port.
        let published = tcp.iter().copied().find_map(|m| {
            let (a, b) = range(m, "published", "published_last")?;
            let (target, target_last) = range(m, "target", "target_last")?;
            (a..=b).contains(&asked).then(|| {
                let port = if target_last > target {
                    target
                        .checked_add(asked - a)
                        .filter(|port| *port <= target_last)
                } else {
                    Some(target)
                };
                port.map(|port| Route {
                    port,
                    host: host(m),
                })
            })
        });
        if let Some(route) = published {
            return route;
        }
        return tcp.iter().copied().find_map(|m| {
            let (a, b) = range(m, "target", "target_last")?;
            (a..=b).contains(&asked).then(|| Route {
                port: asked,
                host: host(m),
            })
        });
    }
    let first = tcp
        .iter()
        .copied()
        .find(|m| port_of(&m["published"]).is_some())
        .or_else(|| tcp.first().copied())?;
    Some(Route {
        port: port_of(&first["target"])?,
        host: host(first),
    })
}

/// Adds `port` of `protocol` to `out` once (`seen`): public when it is the route, else internal.
fn port_entry(
    seen: &mut BTreeSet<(u16, &'static str)>,
    out: &mut Vec<Value>,
    port: u16,
    protocol: &'static str,
    public: bool,
) {
    if !seen.insert((port, protocol)) {
        return;
    }
    let mut entry = json!({
        "name": port_name(port, protocol),
        "port": port,
        "expose": if public { "public" } else { "internal" },
    });
    if protocol == "udp" {
        entry["protocol"] = json!("udp");
    }
    out.push(entry);
}

/// A port, or a range of them, as Compose writes it (`8000`, `8000-8010`).
fn span(first: u16, last: u16) -> String {
    if first == last {
        first.to_string()
    } else {
        format!("{first}-{last}")
    }
}

/// A port of the document: a number from 1 to 65535.
fn port_of(value: &Value) -> Option<u16> {
    value
        .as_u64()
        .and_then(|p| u16::try_from(p).ok())
        .filter(|p| *p > 0)
}

/// A process port's name: `p<port>`, or `p<port>-udp`.
fn port_name(port: u16, protocol: &str) -> String {
    if protocol == "udp" {
        format!("p{port}-udp")
    } else {
        format!("p{port}")
    }
}

/// Whether `name` is a name the kind reads (`^[a-z][a-z0-9-]{0,40}$`): a process's, a volume's.
pub(crate) fn is_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    name.len() <= 41
        && bytes.next().is_some_and(|b| b.is_ascii_lowercase())
        && bytes.all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// Whether `path` is a mount path the kind reads (`^/[A-Za-z0-9/_.~-]*$`, at most 512 bytes).
fn is_path(path: &str) -> bool {
    path.len() <= 512
        && path.starts_with('/')
        && path
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'_' | b'.' | b'~' | b'-'))
}

/// `image` as the kind reads an image reference: Compose's short forms in full (`postgres:17` is
/// `docker.io/library/postgres:17`, `org/app` is `docker.io/org/app`), then a registry and a
/// repository in lowercase and an optional tag or `sha256` digest, at most 300 bytes; `None` when
/// it is not one (a variable, a capital letter).
fn normalized(image: &str) -> Option<String> {
    let first = image.split('/').next().unwrap_or_default();
    let has_registry =
        image.contains('/') && (first.contains('.') || first.contains(':') || first == "localhost");
    let full = if !image.contains('/') {
        format!("docker.io/library/{image}")
    } else if has_registry {
        image.to_owned()
    } else {
        format!("docker.io/{image}")
    };
    is_image(&full).then_some(full)
}

/// The registry hosts of the images `detection`'s services run by tag, each once: a service with
/// a build runs what the build makes. The plan asks the workspace which of them it has a registry
/// connection for ([`mapped`]'s `registries`). A host is read as
/// the stack build reads it ([`Reference::registry`]), of the images it would
/// pin and the kind reads ([`Out::pulled`]).
pub(crate) fn pulled_hosts(detection: &Value) -> BTreeSet<String> {
    detection["services"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|service| !service["build"].is_object())
        .filter_map(|service| service["image"].as_str())
        .filter(|image| normalized(image).is_some())
        .filter_map(|image| image.parse::<Reference>().ok())
        .filter(|reference| reference.digest().is_none())
        .map(|reference| reference.registry().to_owned())
        .collect()
}

/// Whether `image` names a tag beside its digest (`postgres:17@sha256:…`, the form pinning tools
/// write) and is an image the kind reads once the tag is dropped.
fn tag_beside_digest(image: &str) -> bool {
    let Some((name, digest)) = image.split_once('@') else {
        return false;
    };
    let (path, last) = name.rsplit_once('/').unwrap_or(("", name));
    let Some((repository, _tag)) = last.split_once(':') else {
        return false;
    };
    let untagged = if path.is_empty() {
        format!("{repository}@{digest}")
    } else {
        format!("{path}/{repository}@{digest}")
    };
    normalized(&untagged).is_some()
}

/// Whether `image` matches the kind's image reference:
/// `^[a-z0-9][a-z0-9.:-]*(/[a-z0-9._-]+)+(:[A-Za-z0-9._-]{1,128}|@sha256:[0-9a-f]{64})?$`, of 3
/// to 300 bytes.
fn is_image(image: &str) -> bool {
    if !(3..=300).contains(&image.len()) {
        return false;
    }
    let (name, digest) = match image.split_once('@') {
        Some((name, digest)) => (name, Some(digest)),
        None => (image, None),
    };
    let digest_ok = digest.is_none_or(|d| {
        d.strip_prefix("sha256:").is_some_and(|hex| {
            hex.len() == 64
                && hex
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        })
    });
    let Some((registry, rest)) = name.split_once('/') else {
        return false;
    };
    // A tag follows the last `:` after the last `/`, and only without a digest.
    let (path, tag) = match rest.rsplit_once(':') {
        Some((path, tag)) if !tag.contains('/') => (path, Some(tag)),
        _ => (rest, None),
    };
    let tag_ok = tag.is_none_or(|t| {
        digest.is_none()
            && (1..=128).contains(&t.len())
            && t.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    });
    let registry_ok = registry
        .bytes()
        .next()
        .is_some_and(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        && registry.bytes().all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b':' | b'-')
        });
    let path_ok = path.split('/').all(|part| {
        !part.is_empty()
            && part.bytes().all(|b| {
                b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'-')
            })
    });
    digest_ok && tag_ok && registry_ok && path_ok
}

/// At most [`LISTED_MAX`] of `names`, then how many more.
fn listed<S: AsRef<str>>(names: &[S]) -> String {
    listed_of(names, names.len())
}

/// At most [`LISTED_MAX`] of the first `names` of `total`, then how many more.
fn listed_of<S: AsRef<str>>(names: &[S], total: usize) -> String {
    let shown: Vec<&str> = names.iter().take(LISTED_MAX).map(AsRef::as_ref).collect();
    let more = total.saturating_sub(shown.len());
    if more == 0 {
        shown.join(", ")
    } else {
        format!("{} and {more} more", shown.join(", "))
    }
}

#[cfg(test)]
mod tests;
