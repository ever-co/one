use std::collections::BTreeSet;

use ever_one_preflight_api::{Level, Next};
use serde_json::{Value, json};

use super::{Mapped, Registries, VOLUME_SIZE_MIB, is_image, mapped, normalized, pulled_hosts};

/// A stack's detection of `services` (each filled with the fields a detection writes), its
/// `primary` and the `port` asked.
fn detection(services: &[Value], primary: Option<&str>, port: Option<u16>) -> Value {
    let services: Vec<Value> = services.iter().map(filled).collect();
    json!({ "kind": "stack", "stack_file": "compose.yaml", "services": services,
        "primary": primary, "port": port })
}

/// `service` with the lists a detection always writes, empty when it gives none; a dependency
/// named alone is one that waits for the service to start, as a detection writes it.
fn filled(service: &Value) -> Value {
    let mut out = service.clone();
    for key in [
        "ports",
        "port_variables",
        "volumes",
        "depends_on",
        "environment",
        "env_files",
        "expose",
        "not_carried",
    ] {
        if out.get(key).is_none() {
            out[key] = json!([]);
        }
    }
    if let Some(dependencies) = out["depends_on"].as_array_mut() {
        for dependency in dependencies {
            if let Some(name) = dependency.as_str() {
                *dependency = json!({ "service": name, "condition": "started" });
            }
        }
    }
    out
}

/// The findings of `m` that are blockers, as `(code, subject)`.
fn blockers(m: &Mapped) -> Vec<(&str, &str)> {
    m.findings
        .iter()
        .filter(|f| f.is_blocker())
        .map(|f| (f.code.as_str(), f.subject.as_str()))
        .collect()
}

/// The fix of `m`'s finding of `code`, or nothing.
fn fix_of<'a>(m: &'a Mapped, code: &str) -> &'a str {
    m.findings
        .iter()
        .find(|f| f.code == code)
        .map_or("", |f| f.fix.as_str())
}

/// A port mapping of the document: `target`, published on `published`, over TCP.
fn port(target: u16, published: Option<u16>) -> Value {
    json!({ "target": target, "published": published, "host_ip": null, "protocol": "tcp" })
}

/// `image` pinned by a digest, as a deploy runs it (a tag blocks where
/// the workspace has no registry to pin it, and these plans have none).
fn pinned(image: &str) -> String {
    format!("{image}@sha256:{}", "0123456789abcdef".repeat(4))
}

/// The plan of `detection` with no variable given, in a workspace with no registry connection.
fn plan(detection: &Value) -> Mapped {
    plan_connected(detection, &[])
}

/// The plan of `detection` with no variable given, in a workspace with a registry connection for
/// each of `hosts`.
fn plan_connected(detection: &Value, hosts: &[&str]) -> Mapped {
    plan_unchecked(detection, hosts, &[])
}

/// The plan of `detection` with no variable given, in a workspace with a registry connection for
/// each of `hosts`, where the lookup of each of `unchecked` failed.
fn plan_unchecked(detection: &Value, hosts: &[&str], unchecked: &[&str]) -> Mapped {
    let set = |hosts: &[&str]| hosts.iter().map(|h| (*h).to_owned()).collect();
    let registries = Registries {
        connected: set(hosts),
        unchecked: set(unchecked),
    };
    mapped(detection, &BTreeSet::new(), &registries)
}

/// Each finding as `(level, code, subject)`.
fn said(m: &Mapped) -> Vec<(Level, &str, &str)> {
    m.findings
        .iter()
        .map(|f| (f.level, f.code.as_str(), f.subject.as_str()))
        .collect()
}

/// The ruling's stack: a built `web`, the primary, and a `db` that runs its image with a named
/// volume. Each is a process of its own name; `db`'s image is written in full; its volume is the
/// kind's at 1024 MiB, which the plan says; `web` alone has a route, to the port it publishes;
/// the build is the stack strategy with the stack file.
#[test]
fn a_stack_is_one_resource_of_its_services() {
    let d = detection(
        &[
            json!({ "name": "web", "build": { "context": "web" }, "ports": [port(8080, Some(80))],
                "depends_on": ["db", "cache"] }),
            json!({ "name": "db", "image": pinned("postgres"),
                "volumes": [{ "kind": "volume", "source": "data", "target": "/var/lib/data",
                    "read_only": true }] }),
        ],
        Some("web"),
        None,
    );
    let m = plan(&d);
    assert_eq!(
        m.spec,
        json!({
            "processes": [
                { "name": "web", "ports": [{ "name": "p8080", "port": 8080, "expose": "public" }],
                  "depends_on": { "db": "started" } },
                { "name": "db", "image": pinned("docker.io/library/postgres"),
                  "mounts": [{ "volume": "data", "path": "/var/lib/data", "read_only": true }] }
            ],
            "volumes": [{ "name": "data", "kind": "named", "size_mib": VOLUME_SIZE_MIB }],
            "routes": [{ "name": "web", "process": "web", "port": "p8080" }],
            "build": { "strategy": "stack", "compose_file": "compose.yaml" }
        }),
        "a dependency on a service that is not a process (`cache`) is left out"
    );
    assert_eq!(
        said(&m),
        [
            (Level::Info, "stack.volume_size", "volumes"),
            (Level::Info, "stack.restart_default", "services"),
        ]
    );
    assert!(
        m.findings[0].fix.contains("1024 MiB"),
        "{}",
        m.findings[0].fix
    );
}

/// The route reaches the primary's container port for the port asked: the one it publishes it
/// to (within a range, each to its own), else the one it listens on. Every other published port
/// (another service's, or another of the primary's) is said, never routed; a UDP port is
/// internal and named apart.
#[test]
fn only_the_primarys_port_asked_has_a_route() {
    let ranged = json!({ "target": 3000, "target_last": 3002, "published": 8000,
        "published_last": 8002, "host_ip": null, "protocol": "tcp" });
    let udp = json!({ "target": 53, "published": 53, "host_ip": null, "protocol": "udp" });
    let d = detection(
        &[
            json!({ "name": "web", "image": pinned("example.com/web"), "ports": [ranged, udp] }),
            json!({ "name": "admin", "image": pinned("example.com/admin"),
                "ports": [port(9000, Some(9000))] }),
        ],
        Some("web"),
        Some(8001),
    );
    let m = plan(&d);
    assert_eq!(
        m.spec["routes"],
        json!([{ "name": "web", "process": "web", "port": "p3001" }])
    );
    let exposed: Vec<(&str, &str)> = m.spec["processes"][0]["ports"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|p| {
            (
                p["name"].as_str().unwrap_or_default(),
                p["expose"].as_str().unwrap_or_default(),
            )
        })
        .collect();
    assert_eq!(
        exposed,
        [
            ("p3000", "internal"),
            ("p3001", "public"),
            ("p3002", "internal"),
            ("p53-udp", "internal")
        ]
    );
    assert_eq!(m.spec["processes"][0]["ports"][3]["protocol"], "udp");
    let unrouted = m
        .findings
        .iter()
        .find(|f| f.code == "stack.port_not_routed")
        .map(|f| f.fix.as_str())
        .unwrap_or_default();
    for port in [
        "web 8000→3000",
        "web 8002→3002",
        "web 53→53",
        "admin 9000→9000",
    ] {
        assert!(unrouted.contains(port), "{port}: {unrouted}");
    }
    assert!(
        !unrouted.contains("8001"),
        "the route is not said: {unrouted}"
    );
    // A port asked that the primary only listens on (it publishes none) is reached too. With no
    // port asked, the first it publishes: `a_stack_is_one_resource_of_its_services`.
    let listens = detection(
        &[
            json!({ "name": "web", "image": pinned("example.com/web"), "ports": [port(8080, None)] }),
        ],
        Some("web"),
        Some(8080),
    );
    assert_eq!(plan(&listens).spec["routes"][0]["port"], "p8080");
    assert_eq!(
        said(&plan(&listens)),
        [(Level::Info, "stack.restart_default", "services")]
    );
}

/// What the kind cannot hold blocks the plan, at the service, never dropped: a name that is not
/// a process name, a build the detection did not keep (a remote context: the stack strategy
/// would still read it from the file, even beside an image), an image the kind does not read, a
/// service with nothing to run. Such a service is no process, and a primary that is none has no
/// route.
#[test]
fn what_the_kind_cannot_hold_blocks_the_plan() {
    let mut d = detection(
        &[
            json!({ "name": "Web_1", "image": pinned("example.com/web"), "ports": [port(80, Some(80))] }),
            json!({ "name": "remote" }),
            json!({ "name": "imaged", "image": pinned("example.com/imaged") }),
            json!({ "name": "varied", "image": "${IMAGE}" }),
            json!({ "name": "capital", "image": "Example.com/App:1" }),
            json!({ "name": "empty" }),
            json!({ "name": "ok", "image": pinned("example.com/ok") }),
        ],
        Some("Web_1"),
        None,
    );
    // The detection's records of the two builds it did not keep, and a finding of another code
    // at a build.
    let dropped = |service: &str, code: &str| {
        json!({ "check": "detect", "code": code, "level": "warning",
            "subject": format!("services.{service}.build"), "fix": "…" })
    };
    d["findings"] = json!([
        dropped("remote", "stack.build_dropped"),
        dropped("imaged", "stack.build_dropped"),
        dropped("ok", "stack.unsupported"),
    ]);
    let m = plan(&d);
    assert_eq!(
        said(&m),
        [
            (Level::Blocker, "stack.service_name", "services.Web_1"),
            (
                Level::Blocker,
                "stack.build_unsupported",
                "services.remote.build"
            ),
            (
                Level::Blocker,
                "stack.build_unsupported",
                "services.imaged.build"
            ),
            (
                Level::Blocker,
                "stack.image_unsupported",
                "services.varied.image"
            ),
            (
                Level::Blocker,
                "stack.image_unsupported",
                "services.capital.image"
            ),
            (Level::Blocker, "stack.nothing_to_run", "services.empty"),
            (Level::Info, "stack.restart_default", "services"),
        ]
    );
    assert_eq!(
        m.spec["processes"],
        json!([{ "name": "ok", "image": pinned("example.com/ok") }])
    );
    assert!(m.spec.get("routes").is_none(), "{}", m.spec);
}

/// The plan never interpolates an image. H11's stack
/// strategy reads the file as written and refuses an image that takes a variable, with or without
/// a build, so the plan blocks it at the image: a default beside a build (`web`, which the
/// detection keeps), a variable with no default, which Compose resolves to
/// an empty tag when it is unset (`api`), and an unbraced one (`job`). Each is said once, no
/// process carries a variable, and `db` runs its image as before.
#[test]
fn an_image_that_takes_a_variable_blocks_the_plan() {
    let d = detection(
        &[
            json!({ "name": "web", "image": "${REGISTRY:-registry.example.com/acme}/web:1",
                "build": { "context": "." }, "ports": [port(8080, Some(80))] }),
            json!({ "name": "api", "image": "example.com/app:${TAG}" }),
            json!({ "name": "job", "image": "$REGISTRY/job:1" }),
            json!({ "name": "db", "image": pinned("postgres") }),
        ],
        Some("web"),
        None,
    );
    let m = plan(&d);
    assert_eq!(
        said(&m),
        [
            (
                Level::Blocker,
                "stack.image_unsupported",
                "services.web.image"
            ),
            (
                Level::Blocker,
                "stack.image_unsupported",
                "services.api.image"
            ),
            (
                Level::Blocker,
                "stack.image_unsupported",
                "services.job.image"
            ),
            (Level::Info, "stack.restart_default", "services"),
        ]
    );
    for finding in m.findings.iter().filter(|f| f.is_blocker()) {
        assert!(
            finding
                .fix
                .starts_with("The service's image takes a variable"),
            "{}",
            finding.fix
        );
    }
    assert_eq!(
        m.spec["processes"],
        json!([{ "name": "db", "image": pinned("docker.io/library/postgres") }])
    );
    assert!(!m.spec.to_string().contains('$'), "{}", m.spec);
}

/// Only a named volume maps: a bind mount, an anonymous volume or a tmpfs is a blocker ("stack
/// volumes are not supported yet"), and so is a named volume the kind cannot name or mount, so a
/// service never loses its data quietly.
#[test]
fn a_mount_that_is_not_a_named_volume_blocks_the_plan() {
    let mount = |kind: &str, source: Option<&str>, target: &str| {
        json!({
            "kind": kind, "source": source, "target": target, "read_only": false
        })
    };
    let d = detection(
        &[
            json!({ "name": "bind", "image": pinned("example.com/b"),
                "volumes": [mount("bind", Some("./data"), "/data"),
                    mount("bind", None, "/run/sock")] }),
            json!({ "name": "anon", "image": pinned("example.com/a"),
                "volumes": [mount("anonymous", None, "/data"), mount("tmpfs", None, "/tmp")] }),
            json!({ "name": "named", "image": pinned("example.com/n"),
                "volumes": [mount("volume", Some("Data"), "/data"),
                    mount("volume", Some("ok"), "/da ta")] }),
        ],
        None,
        None,
    );
    let m = plan(&d);
    assert_eq!(
        said(&m),
        [
            (
                Level::Blocker,
                "stack.volume_unsupported",
                "services.bind.volumes"
            ),
            (
                Level::Blocker,
                "stack.volume_unsupported",
                "services.anon.volumes"
            ),
            (
                Level::Blocker,
                "stack.volume_unsupported",
                "services.named.volumes"
            ),
        ]
    );
    assert!(
        m.findings[0]
            .fix
            .contains("stack volumes are not supported yet"),
        "{}",
        m.findings[0].fix
    );
    assert!(
        m.findings[1].fix.starts_with("2 of"),
        "{}",
        m.findings[1].fix
    );
    assert_eq!(m.spec["processes"], json!([]));
    assert!(m.spec.get("volumes").is_none(), "{}", m.spec);
}

/// A mount the detection did not keep (its record,
/// `stack.mount_dropped`, at the service's `volumes`) blocks the plan as a bind mount does, so a
/// service never runs without a mount its file declares: its kept named volume is not planned,
/// and the service is no process. A service with no such record plans its named volume.
#[test]
fn a_mount_the_detection_did_not_keep_blocks_the_plan() {
    let named = |source: &str| {
        json!({
            "kind": "volume", "source": source, "target": "/data", "read_only": false
        })
    };
    let mut d = detection(
        &[
            json!({ "name": "db", "image": pinned("example.com/db"), "volumes": [named("data")] }),
            json!({ "name": "ok", "image": pinned("example.com/ok"), "volumes": [named("kept")] }),
        ],
        None,
        None,
    );
    d["findings"] = json!([
        { "check": "detect", "code": "stack.mount_dropped", "level": "warning",
          "subject": "services.db.volumes", "fix": "1 of the 2 mounts…" },
        { "check": "detect", "code": "stack.unsupported", "level": "warning",
          "subject": "services.ok.volumes", "fix": "…" }
    ]);
    let m = plan(&d);
    assert_eq!(
        said(&m),
        [
            (
                Level::Blocker,
                "stack.volume_unsupported",
                "services.db.volumes"
            ),
            (Level::Info, "stack.volume_size", "volumes"),
            (Level::Info, "stack.restart_default", "services"),
        ]
    );
    assert!(
        m.findings[0]
            .fix
            .contains("did not keep some of the mounts"),
        "{}",
        m.findings[0].fix
    );
    assert_eq!(
        m.spec["processes"],
        json!([{ "name": "ok", "image": pinned("example.com/ok"),
            "mounts": [{ "volume": "kept", "path": "/data" }] }])
    );
    assert_eq!(
        m.spec["volumes"],
        json!([{ "name": "kept", "kind": "named", "size_mib": VOLUME_SIZE_MIB }])
    );
}

/// A service the file declares and the detection did not keep (its
/// record, `stack.services_dropped`, at `services`) blocks the plan, so a stack is never
/// deployed in part; the services it kept are still mapped. Without the record, nothing
/// blocks.
#[test]
fn a_service_the_detection_did_not_keep_blocks_the_plan() {
    let mut d = detection(
        &[json!({ "name": "ok", "image": pinned("example.com/ok") })],
        None,
        None,
    );
    let plain = plan(&d);
    assert!(
        said(&plain)
            .iter()
            .all(|(level, _, _)| *level != Level::Blocker),
        "{:?}",
        said(&plain)
    );
    d["findings"] = json!([
        { "check": "detect", "code": "stack.services_dropped", "level": "warning",
          "subject": "services", "fix": "1 of the 2 services…" }
    ]);
    let m = plan(&d);
    assert_eq!(
        said(&m),
        [
            (Level::Blocker, "stack.service_unsupported", "services"),
            (Level::Info, "stack.restart_default", "services"),
        ]
    );
    assert!(
        m.findings[0].fix.contains("never deployed in part"),
        "{}",
        m.findings[0].fix
    );
    assert_eq!(
        m.spec["processes"],
        json!([{ "name": "ok", "image": pinned("example.com/ok") }])
    );
}

/// An image, `tmpfs` mounts, `volumes_from` or `extends`
/// the detection did not keep, and other Compose files the stack file includes (their records)
/// block the plan, each at its record's subject, so a stack never runs what its plan did not
/// show: no service is a process, and the kept named volume is not planned. An image dropped
/// beside a build blocks too, and a service whose image alone was dropped is not also said to
/// have nothing to run. Without the records, the same services plan.
#[test]
fn what_the_detection_did_not_keep_elsewhere_blocks_the_plan() {
    let mut d = detection(
        &[
            json!({ "name": "imageless" }),
            json!({ "name": "built", "build": { "context": "web" } }),
            json!({
                "name": "scratch", "image": pinned("example.com/s"),
                "volumes": [{ "kind": "volume", "source": "data", "target": "/data",
                    "read_only": false }]
            }),
            json!({ "name": "shared", "image": pinned("example.com/v") }),
            json!({ "name": "child", "image": pinned("example.com/c") }),
        ],
        None,
        None,
    );
    let record = |code: &str, subject: &str| {
        json!({ "check": "detect", "code": code, "level": "warning", "subject": subject,
            "fix": "…" })
    };
    d["findings"] = json!([
        record("stack.include_dropped", "include"),
        record("stack.image_dropped", "services.imageless.image"),
        record("stack.image_dropped", "services.built.image"),
        record("stack.tmpfs_dropped", "services.scratch.tmpfs"),
        record("stack.volumes_from_dropped", "services.shared"),
        record("stack.extends_dropped", "services.child"),
    ]);
    let m = plan(&d);
    let blocked = [
        (
            "stack.image_unsupported",
            "services.imageless.image",
            "did not keep the service's image",
        ),
        (
            "stack.image_unsupported",
            "services.built.image",
            "did not keep the service's image",
        ),
        (
            "stack.volume_unsupported",
            "services.scratch.tmpfs",
            "stack volumes are not supported yet",
        ),
        (
            "stack.volume_unsupported",
            "services.shared",
            "stack volumes are not supported yet",
        ),
        ("stack.extends_unsupported", "services.child", "(`extends`)"),
        ("stack.include_unsupported", "include", "(`include`)"),
    ];
    assert_eq!(
        said(&m),
        blocked
            .iter()
            .map(|(code, subject, _)| (Level::Blocker, *code, *subject))
            .collect::<Vec<_>>()
    );
    for (finding, (_, _, words)) in m.findings.iter().zip(blocked) {
        assert!(
            finding.fix.contains(words),
            "{}: {}",
            finding.code,
            finding.fix
        );
    }
    assert_eq!(m.spec["processes"], json!([]));
    assert!(m.spec.get("volumes").is_none(), "{}", m.spec);
    // Without the records: every service plans but the one with nothing to run.
    d["findings"] = json!([]);
    let plain = plan(&d);
    assert_eq!(
        said(&plain),
        [
            (Level::Blocker, "stack.nothing_to_run", "services.imageless"),
            (Level::Info, "stack.volume_size", "volumes"),
            (Level::Info, "stack.restart_default", "services"),
        ]
    );
    let planned: Vec<&str> = plain.spec["processes"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|p| p["name"].as_str())
        .collect();
    assert_eq!(planned, ["built", "scratch", "shared", "child"]);
}

/// More ports, mounts or dependencies than a process takes block the plan; at the limit, they
/// are planned.
#[test]
fn more_than_a_process_takes_blocks_the_plan() {
    let ports = |n: u16| -> Vec<Value> { (1..=n).map(|p| port(p, None)).collect() };
    let mounts = |n: usize| -> Vec<Value> {
        (0..n)
            .map(|i| {
                json!({
                    "kind": "volume", "source": format!("v{i}"),
                    "target": format!("/d{i}"), "read_only": false
                })
            })
            .collect()
    };
    let names: Vec<String> = (0..33).map(|i| format!("s{i}")).collect();
    let mut services: Vec<Value> = names
        .iter()
        .map(|n| json!({ "name": n, "image": pinned("example.com/s") }))
        .collect();
    services.push(json!({
        "name": "wide", "image": pinned("example.com/w"), "ports": ports(33),
        "volumes": mounts(33), "depends_on": names
    }));
    services.push(json!({
        "name": "edge", "image": pinned("example.com/e"), "ports": ports(32),
        "volumes": mounts(32), "depends_on": names[..32]
    }));
    let m = plan(&detection(&services, None, None));
    let blockers: Vec<(&str, &str)> = said(&m)
        .into_iter()
        .filter(|(level, ..)| *level == Level::Blocker)
        .map(|(_, code, subject)| (code, subject))
        .collect();
    assert_eq!(
        blockers,
        [
            ("stack.ports", "services.wide.ports"),
            ("stack.volume_unsupported", "services.wide.volumes"),
            ("stack.depends_on", "services.wide.depends_on"),
        ]
    );
    let edge = m.spec["processes"]
        .as_array()
        .and_then(|p| p.iter().find(|p| p["name"] == "edge"))
        .cloned()
        .unwrap_or_default();
    assert_eq!(edge["ports"].as_array().map(Vec::len), Some(32));
    assert_eq!(edge["mounts"].as_array().map(Vec::len), Some(32));
    assert_eq!(
        edge["depends_on"].as_object().map(serde_json::Map::len),
        Some(32)
    );
}

/// Only names reach the plan: the names a service's `environment` sets that no variable of the
/// plan gives are a warning that asks for them (`set_variable`), each once; a name given is not
/// said; an `env_file` a deploy does not read is said at the service. Nothing in the spec is a
/// value of the file.
#[test]
fn what_the_person_gives_is_said_by_name() {
    let d = detection(
        &[
            json!({ "name": "web", "image": pinned("example.com/web"),
                "environment": ["DATABASE_URL", "SITE"], "env_files": [".env.web"] }),
            json!({ "name": "db", "image": pinned("example.com/db"),
                "environment": ["SITE", "PASSWORD_FILE"] }),
        ],
        None,
        None,
    );
    let given: BTreeSet<String> = ["DATABASE_URL".to_owned()].into();
    let m = mapped(&d, &given, &Registries::default());
    assert_eq!(
        said(&m),
        [
            (Level::Warning, "stack.env_file", "services.web.env_file"),
            (Level::Warning, "stack.environment", "environment"),
            (Level::Info, "stack.restart_default", "services"),
        ]
    );
    let environment = &m.findings[1];
    assert_eq!(environment.next, Some(Next::SetVariable));
    assert!(
        environment.fix.contains("PASSWORD_FILE, SITE") && !environment.fix.contains("DATABASE"),
        "{}",
        environment.fix
    );
    assert_eq!(m.findings[0].next, Some(Next::SetVariable));
    let spec = m.spec.to_string();
    for name in ["DATABASE_URL", "SITE", "PASSWORD_FILE", ".env.web"] {
        assert!(!spec.contains(name), "{name}: {spec}");
    }
}

/// Compose's short image forms are written in full as the kind reads them; what the kind does
/// not read is `None`.
#[test]
fn an_image_is_written_as_the_kind_reads_it() {
    let digest = format!("example.com/org/app@sha256:{}", "a".repeat(64));
    // A tag beside a digest, the form pinning tools write: the kind reads the digest alone.
    let tagged = format!("postgres:17@sha256:{}", "a".repeat(64));
    for (image, full) in [
        ("postgres:17", Some("docker.io/library/postgres:17")),
        ("postgres", Some("docker.io/library/postgres")),
        ("org/app:1.2", Some("docker.io/org/app:1.2")),
        ("example.com/org/app:1", Some("example.com/org/app:1")),
        ("localhost/app", Some("localhost/app")),
        ("example.com:5000/app:v1", Some("example.com:5000/app:v1")),
        (digest.as_str(), Some(digest.as_str())),
        ("${IMAGE}", None),
        ("Org/App", None),
        ("example.com/app:", None),
        ("example.com/app:1@sha256:abc", None),
        (tagged.as_str(), None),
        ("example.com//app", None),
    ] {
        assert_eq!(normalized(image).as_deref(), full, "{image}");
    }
    assert!(!is_image("a/"), "too short");
    assert!(
        !is_image(&format!("example.com/{}", "a".repeat(300))),
        "too long"
    );
}

/// A mapping of every port, published and in the container (`1-65535:1-65535`).
fn every_port() -> Value {
    json!({ "target": 1, "target_last": 65535, "published": 1, "published_last": 65535,
        "host_ip": null, "protocol": "tcp" })
}

/// A port range is counted before it is expanded. A range past what a process
/// takes blocks at the service's ports (`stack.ports`) and none of its ports is expanded, so none
/// is said unrouted; the unrouted ports of the other services are listed, at most eight of them,
/// then how many more.
#[test]
fn a_port_range_past_what_a_process_takes_is_never_expanded() {
    let twenty: Vec<Value> = (1..=20).map(|p| port(p, Some(1000 + p))).collect();
    let d = detection(
        &[
            json!({ "name": "wide", "image": pinned("example.com/w"), "ports": [every_port()] }),
            json!({ "name": "many", "image": pinned("example.com/m"), "ports": twenty }),
        ],
        None,
        None,
    );
    let m = plan(&d);
    assert_eq!(
        said(&m),
        [
            (Level::Blocker, "stack.ports", "services.wide.ports"),
            (Level::Info, "stack.port_not_routed", "routes"),
            (Level::Info, "stack.restart_default", "services"),
        ]
    );
    assert!(
        fix_of(&m, "stack.ports").contains("more than 32"),
        "{}",
        fix_of(&m, "stack.ports")
    );
    let unrouted = fix_of(&m, "stack.port_not_routed");
    assert!(
        unrouted.contains("many 1001→1") && unrouted.contains("and 12 more"),
        "{unrouted}"
    );
    assert!(!unrouted.contains("wide"), "{unrouted}");
}

/// 64 services, each with 64 mappings of every port (what the detection keeps
/// at most), plan in bounded time, each blocked once at its ports and nothing expanded. Code that
/// expands the ranges would expand about 268 million ports twice per plan.
#[test]
fn every_port_of_every_service_plans_in_bounded_time() {
    let services: Vec<Value> = (0..64)
        .map(|i| {
            json!({ "name": format!("s{i}"), "image": pinned("example.com/s"),
                "ports": vec![every_port(); 64] })
        })
        .collect();
    let d = detection(&services, None, None);
    let started = std::time::Instant::now();
    let m = plan(&d);
    let took = started.elapsed();
    assert!(took < std::time::Duration::from_mins(1), "{took:?}");
    let expected: Vec<String> = (0..64).map(|i| format!("services.s{i}.ports")).collect();
    assert_eq!(
        blockers(&m),
        expected
            .iter()
            .map(|s| ("stack.ports", s.as_str()))
            .collect::<Vec<_>>()
    );
    assert!(
        m.findings.iter().all(|f| f.code != "stack.port_not_routed"),
        "{:?}",
        said(&m)
    );
}

/// A command from the file is not planned yet, since
/// it is a literal of the file and the plan takes no value. A built worker with `command` (the
/// detection's `not_carried`) and a service with `entrypoint` each block at that key and are no
/// process, so the worker never runs its image's own command as a second web server.
#[test]
fn a_worker_with_a_command_blocks_at_its_command() {
    let d = detection(
        &[
            json!({ "name": "web", "build": { "context": "." }, "ports": [port(8000, Some(80))] }),
            json!({ "name": "worker", "build": { "context": "." }, "not_carried": ["command"] }),
            json!({ "name": "init", "image": pinned("example.com/i"), "not_carried": ["entrypoint"] }),
        ],
        Some("web"),
        None,
    );
    let m = plan(&d);
    assert_eq!(
        blockers(&m),
        [
            ("stack.command_unsupported", "services.worker.command"),
            ("stack.command_unsupported", "services.init.entrypoint"),
        ]
    );
    for finding in m.findings.iter().filter(|f| f.is_blocker()) {
        assert!(
            finding
                .fix
                .contains("a command from the file is not planned yet"),
            "{}",
            finding.fix
        );
    }
    let planned: Vec<&str> = m.spec["processes"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|p| p["name"].as_str())
        .collect();
    assert_eq!(planned, ["web"]);
}

/// What a service runs with maps as the Compose importer maps it. A
/// dependency on a healthy service waits for it to be healthy (`service_healthy`); `expose` adds
/// internal ports; an HTTP healthcheck on the service is its readiness probe, its port added;
/// replicas, the CPU and memory limits and the restart policy are the process's (`no` is
/// `never`, `unless-stopped` is `always`). Nothing blocks; only the probe is said.
#[test]
fn what_a_service_runs_with_is_planned() {
    let d = detection(
        &[
            json!({ "name": "web", "image": pinned("example.com/web"), "ports": [port(8080, Some(80))],
                "expose": [9000, 8080], "probe": { "port": 8081, "path": "/health" },
                "replicas": 3, "cpu_millis": 500, "memory_mib": 256, "restart": "on_failure",
                "depends_on": [{ "service": "db", "condition": "healthy" },
                    { "service": "cache", "condition": "started" }] }),
            json!({ "name": "db", "image": pinned("example.com/db"), "restart": "no" }),
            json!({ "name": "cache", "image": pinned("example.com/c"), "restart": "unless_stopped" }),
            json!({ "name": "queue", "image": pinned("example.com/q"), "restart": "always",
                "replicas": 0 }),
        ],
        Some("web"),
        None,
    );
    let m = plan(&d);
    assert_eq!(
        said(&m),
        [(Level::Info, "stack.healthcheck_probe", "services")]
    );
    assert_eq!(
        m.spec["processes"],
        json!([
            { "name": "web", "image": pinned("example.com/web"),
              "ports": [{ "name": "p8080", "port": 8080, "expose": "public" },
                  { "name": "p9000", "port": 9000, "expose": "internal" },
                  { "name": "p8081", "port": 8081, "expose": "internal" }],
              "probes": { "port": "p8081", "readiness": "/health" },
              "depends_on": { "cache": "started", "db": "healthy" },
              "replicas": 3, "cpu_millis": 500, "memory_mib": 256, "restart": "on-failure" },
            { "name": "db", "image": pinned("example.com/db"), "restart": "never" },
            { "name": "cache", "image": pinned("example.com/c"), "restart": "always" },
            { "name": "queue", "image": pinned("example.com/q"), "replicas": 0, "restart": "always" }
        ])
    );
}

/// A count the kind cannot hold blocks at its key, never cut to fit:
/// replicas past 1000, CPU past 1024 cores, memory past 4 TiB.
#[test]
fn a_limit_the_kind_cannot_hold_blocks_the_plan() {
    let d = detection(
        &[
            json!({ "name": "a", "image": pinned("example.com/a"), "replicas": 1001 }),
            json!({ "name": "b", "image": pinned("example.com/b"), "cpu_millis": 1_024_001 }),
            json!({ "name": "c", "image": pinned("example.com/c"), "memory_mib": 4_194_305 }),
            json!({ "name": "d", "image": pinned("example.com/d"), "replicas": 1000,
                "cpu_millis": 1_024_000, "memory_mib": 4_194_304 }),
        ],
        None,
        None,
    );
    let m = plan(&d);
    assert_eq!(
        blockers(&m),
        [
            ("stack.limit_unsupported", "services.a.deploy.replicas"),
            (
                "stack.limit_unsupported",
                "services.b.deploy.resources.limits.cpus"
            ),
            (
                "stack.limit_unsupported",
                "services.c.deploy.resources.limits.memory"
            ),
        ]
    );
    assert_eq!(
        m.spec["processes"],
        json!([{ "name": "d", "image": pinned("example.com/d"), "replicas": 1000,
            "cpu_millis": 1_024_000, "memory_mib": 4_194_304 }])
    );
}

/// A dependency that waits for a service to complete
/// (`service_completed_successfully`) blocks at the service's `depends_on`: a process cannot wait
/// for another to end, and its dependents would start at once.
#[test]
fn a_dependency_on_a_completed_service_blocks_the_plan() {
    let d = detection(
        &[
            json!({ "name": "web", "image": pinned("example.com/web"),
                "depends_on": [{ "service": "migrate", "condition": "completed" }] }),
            json!({ "name": "migrate", "image": pinned("example.com/m"), "restart": "no" }),
        ],
        None,
        None,
    );
    let m = plan(&d);
    assert_eq!(
        blockers(&m),
        [("stack.depends_on_unsupported", "services.web.depends_on")]
    );
    assert!(
        fix_of(&m, "stack.depends_on_unsupported").contains("service_completed_successfully"),
        "{}",
        fix_of(&m, "stack.depends_on_unsupported")
    );
}

/// A named volume the file makes other than a plain local one at its top
/// level (`external: true`, a `driver` other than `local`, `driver_opts`: the detection's
/// `volumes` in `not_carried`) blocks at the service's mounts, and its fix says why for each
/// cause: an external volume would be a new, empty one, a driver's a plain one;
/// a healthcheck that is not a bare fetch of the service blocks at it.
#[test]
fn an_external_volume_blocks_the_plan() {
    let d = detection(
        &[
            json!({ "name": "db", "image": pinned("example.com/db"),
                "volumes": [{ "kind": "volume", "source": "data", "target": "/data",
                    "read_only": false }],
                "not_carried": ["healthcheck", "volumes"] }),
            json!({ "name": "ok", "image": pinned("example.com/ok") }),
        ],
        None,
        None,
    );
    let m = plan(&d);
    assert_eq!(
        blockers(&m),
        [
            ("stack.healthcheck_unsupported", "services.db.healthcheck"),
            ("stack.volume_unsupported", "services.db.volumes"),
        ]
    );
    for cause in [
        "With `external: true`",
        "new, empty volume",
        "`driver_opts`",
        "a plain volume instead",
    ] {
        assert!(
            fix_of(&m, "stack.volume_unsupported").contains(cause),
            "{cause}: {}",
            fix_of(&m, "stack.volume_unsupported")
        );
    }
    assert_eq!(
        m.spec["processes"],
        json!([{ "name": "ok", "image": pinned("example.com/ok") }])
    );
    assert!(m.spec.get("volumes").is_none(), "{}", m.spec);
}

/// `key` in a service's `not_carried` blocks the plan at that key, and the service is no process.
fn blocks_at_its_key(key: &str) {
    let d = detection(
        &[json!({ "name": "app", "image": pinned("example.com/app"), "not_carried": [key] })],
        None,
        None,
    );
    let m = plan(&d);
    let subject = format!("services.app.{key}");
    assert_eq!(
        blockers(&m),
        [("stack.key_unsupported", subject.as_str())],
        "{key}"
    );
    assert!(
        m.findings[0].fix.contains(&format!("`{key}`")),
        "{key}: {}",
        m.findings[0].fix
    );
    assert_eq!(m.spec["processes"], json!([]), "{key}");
}

/// `secrets` block the plan at the service's key (a deploy would run it
/// without its secret files).
#[test]
fn secrets_block_the_plan() {
    blocks_at_its_key("secrets");
}

/// `configs` block the plan at the service's key.
#[test]
fn configs_block_the_plan() {
    blocks_at_its_key("configs");
}

/// `network_mode` blocks the plan at the service's key.
#[test]
fn a_network_mode_blocks_the_plan() {
    blocks_at_its_key("network_mode");
}

/// `profiles` block the plan at the service's key (Compose does not start
/// such a service by default, and a deploy would).
#[test]
fn profiles_block_the_plan() {
    blocks_at_its_key("profiles");
}

/// Every other key the reader reads and the stack does not carry blocks
/// the plan at that key.
#[test]
fn every_key_the_stack_does_not_carry_blocks_the_plan() {
    for key in [
        "user",
        "working_dir",
        "cap_add",
        "cap_drop",
        "sysctls",
        "devices",
        "shm_size",
        "init",
        "stop_signal",
        "stop_grace_period",
        "ulimits",
        "privileged",
        "read_only",
        "hostname",
        "extra_hosts",
        "container_name",
    ] {
        blocks_at_its_key(key);
    }
}

/// Published and container ranges of different lengths are refused at the
/// port, as Compose refuses them: `1000-2000:65000-65001` with 1999 asked would overflow a port,
/// and `8000-8010:3000-3001` with 8005 asked would route to a port the process does not have.
/// Each blocks
/// at the service's ports, with no route. A published range to one container port is Compose's
/// own form (one host port of the range), and routes to it.
#[test]
fn ranges_of_different_lengths_block_at_the_port() {
    let ranged = |target: u16, target_last: u16, published: u16, published_last: u16| {
        json!({ "target": target, "target_last": target_last, "published": published,
            "published_last": published_last, "host_ip": null, "protocol": "tcp" })
    };
    for (mapping, asked, shown) in [
        (
            ranged(65000, 65001, 1000, 2000),
            1999,
            "1000-2000:65000-65001",
        ),
        (ranged(3000, 3001, 8000, 8010), 8005, "8000-8010:3000-3001"),
    ] {
        let d = detection(
            &[json!({ "name": "web", "image": pinned("example.com/web"), "ports": [mapping] })],
            Some("web"),
            Some(asked),
        );
        let m = plan(&d);
        assert_eq!(
            blockers(&m),
            [("stack.port_ranges", "services.web.ports")],
            "{shown}"
        );
        assert!(
            fix_of(&m, "stack.port_ranges").contains(shown),
            "{}",
            fix_of(&m, "stack.port_ranges")
        );
        assert!(m.spec.get("routes").is_none(), "{shown}: {}", m.spec);
    }
    let one = json!({ "target": 80, "published": 8000, "published_last": 8010, "host_ip": null,
        "protocol": "tcp" });
    let d = detection(
        &[json!({ "name": "web", "image": pinned("example.com/web"), "ports": [one] })],
        Some("web"),
        Some(8005),
    );
    let m = plan(&d);
    assert_eq!(blockers(&m), []);
    assert_eq!(m.spec["routes"][0]["port"], "p80");
}

/// A primary chosen through a UDP port has no route. The plan blocks and
/// asks for a port (`pick_port`), never planning a stack with no address.
#[test]
fn a_primary_with_no_tcp_route_blocks_the_plan() {
    let udp = json!({ "target": 53, "published": 53, "host_ip": null, "protocol": "udp" });
    let d = detection(
        &[json!({ "name": "dns", "image": pinned("example.com/dns"), "ports": [udp] })],
        Some("dns"),
        None,
    );
    let m = plan(&d);
    assert_eq!(blockers(&m), [("stack.no_route", "services.dns.ports")]);
    let blocker = m.findings.iter().find(|f| f.is_blocker());
    assert_eq!(blocker.and_then(|f| f.next), Some(Next::PickPort));
    assert!(m.spec.get("routes").is_none(), "{}", m.spec);
}

/// A port the file binds to a host address (`127.0.0.1:8081:8080`) becomes
/// public only when it is asked. With no port asked, the plan blocks and asks for one
/// (`pick_port`), with no route and the port internal; with 8081 asked, it routes there and warns
/// at the port that the route makes it public.
#[test]
fn a_port_bound_to_a_host_address_is_routed_only_when_asked() {
    let local =
        json!({ "target": 8080, "published": 8081, "host_ip": "127.0.0.1", "protocol": "tcp" });
    let d = |asked: Option<u16>| {
        detection(
            &[
                json!({ "name": "adminer", "image": pinned("example.com/adminer"),
                "ports": [local.clone()] }),
            ],
            Some("adminer"),
            asked,
        )
    };
    let m = plan(&d(None));
    assert_eq!(
        blockers(&m),
        [("stack.port_host_only", "services.adminer.ports")]
    );
    let blocker = m.findings.iter().find(|f| f.is_blocker());
    assert_eq!(blocker.and_then(|f| f.next), Some(Next::PickPort));
    assert!(m.spec.get("routes").is_none(), "{}", m.spec);
    assert_eq!(m.spec["processes"][0]["ports"][0]["expose"], "internal");
    let asked = plan(&d(Some(8081)));
    assert_eq!(blockers(&asked), []);
    assert_eq!(
        asked.spec["routes"],
        json!([{ "name": "web", "process": "adminer", "port": "p8080" }])
    );
    let warned: Vec<(Level, &str, &str)> = said(&asked)
        .into_iter()
        .filter(|(level, ..)| *level == Level::Warning)
        .collect();
    assert_eq!(
        warned,
        [(
            Level::Warning,
            "stack.port_made_public",
            "services.adminer.ports"
        )]
    );
    assert!(
        fix_of(&asked, "stack.port_made_public").contains("127.0.0.1"),
        "{}",
        fix_of(&asked, "stack.port_made_public")
    );
}

/// A stack detection with no services (one an older version stored), or whose
/// services lack what this plan reads (`not_carried`), blocks the
/// plan: detect again.
#[test]
fn a_detection_from_before_blocks_until_it_is_detected_again() {
    let none = json!({ "kind": "stack", "stack_file": "compose.yaml", "primary": null,
        "port": null });
    let m = plan(&none);
    assert_eq!(blockers(&m), [("stack.detect_again", "services")]);
    let mut old = detection(
        &[json!({ "name": "web", "image": pinned("example.com/web") })],
        None,
        None,
    );
    if let Some(service) = old["services"][0].as_object_mut() {
        service.remove("not_carried");
    }
    assert_eq!(blockers(&plan(&old)), [("stack.detect_again", "services")]);
}

/// The detection's record that its budget left values out (`stack.values_dropped`) blocks the
/// plan at the stack: what it dropped (a port, a dependency, a key not carried) may change what
/// runs, and the stack strategy reads the file whole.
#[test]
fn values_the_detection_did_not_keep_block_the_plan() {
    let mut d = detection(
        &[json!({ "name": "web", "image": pinned("example.com/web") })],
        None,
        None,
    );
    d["findings"] = json!([
        { "check": "detect", "code": "stack.values_dropped", "level": "warning",
          "subject": "stack", "fix": "…" }
    ]);
    assert_eq!(blockers(&plan(&d)), [("stack.values_unsupported", "stack")]);
}

/// A service's `labels` (the detection's `labels`
/// in `not_carried`) are a warning at the key, never a blocker: labels change no process, and the
/// platform's route replaces any routing they describe. The service is still a process, and the
/// primary still has its route.
#[test]
fn labels_are_said_and_the_service_still_runs() {
    let d = detection(
        &[
            json!({ "name": "web", "image": pinned("example.com/web"), "ports": [port(80, Some(80))],
            "restart": "always", "not_carried": ["labels"] }),
        ],
        Some("web"),
        None,
    );
    let m = plan(&d);
    assert_eq!(
        said(&m),
        [(
            Level::Warning,
            "stack.labels_ignored",
            "services.web.labels"
        )]
    );
    assert!(
        fix_of(&m, "stack.labels_ignored").contains("route"),
        "{}",
        fix_of(&m, "stack.labels_ignored")
    );
    assert_eq!(
        m.spec["routes"],
        json!([{ "name": "web", "process": "web", "port": "p80" }])
    );
}

/// The processes whose service sets no `restart` are said once, by
/// name (at most 8, then how many more), as an info: the kind restarts a process always, where
/// Compose leaves it stopped. It never blocks; a service that sets one, or that blocks, is not
/// named.
#[test]
fn the_services_with_no_restart_are_said_by_name() {
    let mut services: Vec<Value> = (0..10)
        .map(|i| json!({ "name": format!("s{i}"), "image": pinned("example.com/s") }))
        .collect();
    services.push(json!({ "name": "once", "image": pinned("example.com/s"), "restart": "no" }));
    services.push(json!({ "name": "blocked", "image": pinned("example.com/s"),
        "not_carried": ["user"] }));
    let m = plan(&detection(&services, None, None));
    assert_eq!(
        said(&m),
        [
            (
                Level::Blocker,
                "stack.key_unsupported",
                "services.blocked.user"
            ),
            (Level::Info, "stack.restart_default", "services"),
        ]
    );
    let fix = fix_of(&m, "stack.restart_default");
    assert!(
        fix.starts_with("s0, s1, s2, s3, s4, s5, s6, s7 and 2 more set no `restart`"),
        "{fix}"
    );
    let names = fix.split(" set no").next().unwrap_or_default();
    assert!(
        !names.contains("once") && !names.contains("blocked"),
        "{fix}"
    );
}

/// A value the reader cannot read (the detection's `not_carried`)
/// blocks at its key, and the service is no process: a restart with a retry count
/// (`on-failure:3`), an `expose` range, a limit that is not one. Each fix says why.
#[test]
fn a_value_the_reader_cannot_read_blocks_at_its_key() {
    let d = detection(
        &[
            json!({ "name": "retry", "image": pinned("example.com/a"), "not_carried": ["restart"] }),
            json!({ "name": "range", "image": pinned("example.com/a"), "not_carried": ["expose"] }),
            json!({ "name": "sized", "image": pinned("example.com/a"),
                "not_carried": ["deploy.resources.limits.memory"] }),
        ],
        None,
        None,
    );
    let m = plan(&d);
    assert_eq!(
        blockers(&m),
        [
            ("stack.value_unreadable", "services.retry.restart"),
            ("stack.value_unreadable", "services.range.expose"),
            (
                "stack.value_unreadable",
                "services.sized.deploy.resources.limits.memory"
            ),
        ]
    );
    for (finding, why) in m.findings.iter().zip(["on-failure:3", "3000-3005", "512m"]) {
        assert!(finding.fix.contains(why), "{why}: {}", finding.fix);
    }
    assert_eq!(m.spec["processes"], json!([]));
}

/// Another name or a fixed address on a network (`networks`), and
/// a link under another name (`links`), block at their key: the stack's processes reach each
/// other by service name only, which the fix says.
#[test]
fn another_name_on_a_network_or_a_link_blocks_at_its_key() {
    for key in ["networks", "links"] {
        blocks_at_its_key(key);
        let d = detection(
            &[json!({ "name": "app", "image": pinned("example.com/app"), "not_carried": [key] })],
            None,
            None,
        );
        let m = plan(&d);
        assert!(
            fix_of(&m, "stack.key_unsupported").contains("by service name only"),
            "{key}: {}",
            fix_of(&m, "stack.key_unsupported")
        );
    }
}

/// A port the file publishes on every interface (`0.0.0.0`, `::`:
/// Compose's default written out) is said as that, never as a host address only, both when it
/// blocks (no port asked) and when its route is said (the port asked).
#[test]
fn a_port_on_every_interface_is_said_as_that() {
    for host in ["0.0.0.0", "::"] {
        let mapping =
            json!({ "target": 8080, "published": 8081, "host_ip": host, "protocol": "tcp" });
        let d = |asked: Option<u16>| {
            detection(
                &[json!({ "name": "web", "image": pinned("example.com/web"),
                    "ports": [mapping.clone()], "restart": "always" })],
                Some("web"),
                asked,
            )
        };
        let blocked = plan(&d(None));
        let asked = plan(&d(Some(8081)));
        for fix in [
            fix_of(&blocked, "stack.port_host_only"),
            fix_of(&asked, "stack.port_made_public"),
        ] {
            assert!(
                fix.contains(&format!("every interface of its host ({host}")),
                "{host}: {fix}"
            );
            assert!(!fix.contains("only"), "{host}: {fix}");
        }
    }
}

/// A probe whose path is past 64 bytes blocks at the healthcheck
/// (the detection keeps none), and the fix says what a bare fetch is and what is not one.
#[test]
fn a_probe_path_past_its_bound_blocks_at_the_healthcheck() {
    let long = format!("/{}", "a".repeat(64));
    let d = detection(
        &[json!({ "name": "web", "image": pinned("example.com/web"),
            "probe": { "port": 8080, "path": long } })],
        None,
        None,
    );
    let m = plan(&d);
    assert_eq!(
        blockers(&m),
        [("stack.healthcheck_unsupported", "services.web.healthcheck")]
    );
    let fix = fix_of(&m, "stack.healthcheck_unsupported");
    for part in ["bare fetch", "curl -f", "|| exit 1", "A header", "a pipe"] {
        assert!(fix.contains(part), "{part}: {fix}");
    }
}

/// The healthchecks mapped to the readiness probe are said. The
/// probe reaches the process at its own address and sends that address as `Host`, where the
/// file's check runs against `localhost`, so a service that listens on loopback only, or answers
/// only `Host: localhost`, would never be ready. It does not block. It is said
/// once for the stack, of the processes only, so a service that blocks for another reason (a
/// bind mount) and is never planned is not named.
#[test]
fn a_mapped_healthcheck_says_how_its_probe_reaches_the_process() {
    let d = detection(
        &[
            json!({ "name": "web", "image": pinned("example.com/web"), "restart": "always",
                "probe": { "port": 8080, "path": "/health" } }),
            json!({ "name": "db", "image": pinned("example.com/db"), "restart": "always" }),
            json!({ "name": "api", "image": pinned("example.com/api"), "restart": "always",
                "probe": { "port": 9000, "path": "/ready" } }),
            json!({ "name": "bound", "image": pinned("example.com/b"), "restart": "always",
                "probe": { "port": 8080, "path": "/health" },
                "volumes": [{ "kind": "bind", "source": "./data", "target": "/data",
                    "read_only": false }] }),
        ],
        None,
        None,
    );
    let m = plan(&d);
    assert_eq!(
        said(&m),
        [
            (
                Level::Blocker,
                "stack.volume_unsupported",
                "services.bound.volumes"
            ),
            (Level::Info, "stack.healthcheck_probe", "services"),
        ]
    );
    let fix = fix_of(&m, "stack.healthcheck_probe");
    for part in [
        "web, api",
        "not at `localhost`",
        "`Host`",
        "every interface",
    ] {
        assert!(fix.contains(part), "{part}: {fix}");
    }
    assert!(!fix.contains("bound"), "a service that blocks: {fix}");
    assert_eq!(
        m.spec["processes"][0]["probes"],
        json!({ "port": "p8080", "readiness": "/health" })
    );
}

/// A probe path with a `.` or `..` segment blocks at the
/// healthcheck (curl removes them before sending, the probe would not), as the detection keeps
/// none.
#[test]
fn a_probe_path_with_a_dot_segment_blocks_at_the_healthcheck() {
    for path in ["/a/../health", "/./health", "/health/.."] {
        let d = detection(
            &[json!({ "name": "web", "image": pinned("example.com/web"),
                "probe": { "port": 8080, "path": path } })],
            None,
            None,
        );
        let m = plan(&d);
        assert_eq!(
            blockers(&m),
            [("stack.healthcheck_unsupported", "services.web.healthcheck")],
            "{path}"
        );
        assert!(
            fix_of(&m, "stack.healthcheck_unsupported").contains("no `.` or `..` segment"),
            "{}",
            fix_of(&m, "stack.healthcheck_unsupported")
        );
    }
}

/// A limit a deploy would loosen if it dropped it blocks at its
/// key, with why: a CPU limit (`cpu_quota`, `cpu_period`, `cpuset`), a process limit
/// (`pids_limit`, `deploy.resources.limits.pids`) and a retry count
/// (`deploy.restart_policy.max_attempts`, past the 32 bytes the plan took before).
#[test]
fn a_limit_a_deploy_would_loosen_blocks_at_its_key() {
    for (key, why) in [
        ("cpu_quota", "no CPU cap"),
        ("cpu_period", "no CPU cap"),
        ("cpuset", "no CPU cap"),
        ("pids_limit", "process limit"),
        ("deploy.resources.limits.pids", "process limit"),
        ("deploy.restart_policy.max_attempts", "for ever"),
    ] {
        blocks_at_its_key(key);
        let d = detection(
            &[json!({ "name": "app", "image": pinned("example.com/app"), "not_carried": [key] })],
            None,
            None,
        );
        let m = plan(&d);
        assert!(
            fix_of(&m, "stack.key_unsupported").contains(why),
            "{key}: {}",
            fix_of(&m, "stack.key_unsupported")
        );
    }
}

/// A service that runs its image by tag blocks at its image only
/// where nothing pins the tag. The stack build pins the tag of each service with no build
/// through the workspace's registry for the image's host, whether or not the stack builds
/// another service, and keeps any other tag, which a deploy cannot run (it runs an image by
/// digest only). So a tag of a host the workspace has a registry connection for is planned, with
/// a build in the stack or none, and one of another host blocks, with a build in the stack or
/// none; the fix names the host. A short form (`postgres:17`, of `docker.io`) and an image with no
/// tag are tags too. The hosts the plan asks about are those of the images run by tag, each
/// once: not a pinned one's, nor that of a service with a build, which runs what it builds.
#[test]
fn an_image_run_by_tag_blocks_only_where_no_registry_pins_it() {
    let built = json!({ "name": "web", "image": "built.example.com/web:1",
        "build": { "context": "." }, "restart": "always" });
    let worker = json!({ "name": "worker", "image": "registry.example.com/acme/worker:1.4",
        "restart": "always" });
    let db = json!({ "name": "db", "image": "postgres:17", "restart": "always" });
    let latest = json!({ "name": "latest", "image": "example.com/latest", "restart": "always" });
    let connected = ["registry.example.com"];
    for services in [vec![built.clone(), worker.clone()], vec![worker.clone()]] {
        let m = plan_connected(&detection(&services, None, None), &connected);
        assert!(blockers(&m).is_empty(), "{:?}", m.findings);
        let processes = m.spec["processes"].as_array().unwrap();
        let planned = processes.iter().find(|p| p["name"] == "worker").unwrap();
        assert_eq!(planned["image"], "registry.example.com/acme/worker:1.4");
    }
    for services in [
        vec![db.clone(), latest.clone()],
        vec![built.clone(), worker.clone(), db.clone(), latest.clone()],
    ] {
        let m = plan_connected(&detection(&services, None, None), &connected);
        assert_eq!(
            blockers(&m),
            [
                ("stack.image_not_digest", "services.db.image"),
                ("stack.image_not_digest", "services.latest.image"),
            ]
        );
        let fix = fix_of(&m, "stack.image_not_digest");
        for part in [
            "by tag",
            "no registry connection for `docker.io`",
            "nothing pins the tag",
            "by digest",
            "@sha256:",
            "connect a registry for `docker.io`",
            "give the service a build",
        ] {
            assert!(fix.contains(part), "{part}: {fix}");
        }
    }
    let d = detection(
        &[
            built,
            worker,
            db,
            latest,
            json!({ "name": "pinned", "image": pinned("pinned.example.com/p") }),
        ],
        None,
        None,
    );
    assert_eq!(
        pulled_hosts(&d),
        BTreeSet::from(["docker.io", "example.com", "registry.example.com"].map(str::to_owned))
    );
}

/// A tag of a host whose registry lookup failed is planned as if
/// the host were connected (a passing failure does not block a plan), and a warning at its image
/// names the host and says what fails if the workspace has no connection there. A host that was
/// checked says nothing more.
#[test]
fn a_tag_of_a_host_whose_lookup_failed_is_planned_with_a_warning() {
    let worker = json!({ "name": "worker", "image": "registry.example.com/acme/worker:1.4",
        "restart": "always" });
    let db = json!({ "name": "db", "image": "postgres:17", "restart": "always" });
    let d = detection(&[worker, db], None, None);
    let m = plan_unchecked(&d, &["docker.io"], &["registry.example.com"]);
    assert_eq!(
        said(&m),
        [(
            Level::Warning,
            "stack.registry_unchecked",
            "services.worker.image"
        )]
    );
    let processes = m.spec["processes"].as_array().unwrap();
    let images: Vec<&str> = processes
        .iter()
        .filter_map(|p| p["image"].as_str())
        .collect();
    assert_eq!(
        images,
        [
            "registry.example.com/acme/worker:1.4",
            "docker.io/library/postgres:17"
        ]
    );
    let fix = fix_of(&m, "stack.registry_unchecked");
    for part in [
        "could not check",
        "registry connection for `registry.example.com`",
        "the lookup failed",
        "fails at the release",
        "Plan again",
        "@sha256:",
    ] {
        assert!(fix.contains(part), "{part}: {fix}");
    }
}

/// The plan reads a service's image with the stack build's parser
/// (the registries contract's `Reference`). An image it refuses blocks, under a connected host or
/// none, never as a tag no registry pins; the detection keeps only an image that parser reads, so
/// a detection of this detector never holds one. The host is the one the build pins the tag
/// through (`index.docker.io` is `docker.io`), and a refused image's host is not asked.
///
/// The refusal quotes nothing of the image, as the detection's does,
/// since a part of it may be a credential (`…:1@<token>`): the parser's reason repeats the part
/// it refused, so neither the image nor that part is anywhere in the plan.
#[test]
fn an_image_the_build_does_not_parse_blocks_without_its_text() {
    for (image, refused) in [
        ("registry.example.com/acme/web-:1", "web-"),
        ("registry.example.com/acme/.web:1", ".web"),
        ("registry.example.com/acme/web:-rc1", "-rc1"),
        (
            "registry.example.com/acme/web:1@e2e-only-token-not-a-secret",
            "e2e-only-token-not-a-secret",
        ),
    ] {
        let d = detection(
            &[json!({ "name": "app", "image": image, "restart": "always" })],
            None,
            None,
        );
        for hosts in [vec!["registry.example.com"], vec![]] {
            let m = plan_connected(&d, &hosts);
            assert_eq!(
                blockers(&m),
                [("stack.image_unsupported", "services.app.image")],
                "{image} {hosts:?}"
            );
            let fix = fix_of(&m, "stack.image_unsupported");
            assert!(fix.contains("the stack build reads"), "{image}: {fix}");
            assert!(
                m.spec["processes"].as_array().unwrap().is_empty(),
                "{image}"
            );
            let plan = json!({ "spec": m.spec, "findings": m.findings }).to_string();
            assert!(
                !plan.contains(refused) && !plan.contains(image),
                "{image}: {plan}"
            );
        }
        assert!(pulled_hosts(&d).is_empty(), "{image}");
    }
    let d = detection(
        &[
            json!({ "name": "app", "image": "index.docker.io/library/alpine:3",
            "restart": "always" }),
        ],
        None,
        None,
    );
    assert_eq!(pulled_hosts(&d), BTreeSet::from(["docker.io".to_owned()]));
    let m = plan_connected(&d, &["docker.io"]);
    assert!(blockers(&m).is_empty(), "{:?}", m.findings);
    assert_eq!(
        m.spec["processes"][0]["image"],
        "index.docker.io/library/alpine:3"
    );
}

/// An image with a tag beside its digest (`postgres:17@sha256:…`,
/// the form pinning tools write) is not one the kind reads, and the plan tells the person to drop
/// the tag. An image that is not a reference for another reason keeps the general fix.
#[test]
fn an_image_with_a_tag_beside_its_digest_is_told_to_drop_the_tag() {
    let digest = format!("sha256:{}", "0123456789abcdef".repeat(4));
    for image in [
        format!("postgres:17@{digest}"),
        format!("example.com:5000/app:1@{digest}"),
    ] {
        let d = detection(
            &[json!({ "name": "app", "image": image, "restart": "always" })],
            None,
            None,
        );
        let m = plan(&d);
        assert_eq!(
            blockers(&m),
            [("stack.image_unsupported", "services.app.image")],
            "{image}"
        );
        let fix = fix_of(&m, "stack.image_unsupported");
        assert!(
            fix.contains("drop the tag") && fix.contains("tag beside its digest"),
            "{image}: {fix}"
        );
    }
    for image in ["example.com/app:1@sha256:abc", "Org/App:1"] {
        let d = detection(
            &[json!({ "name": "app", "image": image, "restart": "always" })],
            None,
            None,
        );
        let fix = fix_of(&plan(&d), "stack.image_unsupported").to_owned();
        assert!(
            fix.contains("write the image in full") && !fix.contains("drop the tag"),
            "{image}: {fix}"
        );
    }
}

/// The other limits a deploy would loosen and the protections it would
/// drop block at their key, each with why: a CPU cap (`cpu_count`, `cpu_percent`) or weight
/// (`cpu_shares`), a swap limit (`memswap_limit`), a disk limit (`blkio_config`), a storage limit
/// (`storage_opt`), a custom security profile or label (`security_opt`: every process has
/// `no-new-privileges` and the default seccomp profile already) and another runtime
/// (`runtime`, whose isolation a deploy would drop: N2-r4).
#[test]
fn other_limits_and_protections_a_deploy_would_drop_block_at_their_key() {
    for (key, why) in [
        ("cpu_shares", "default weight"),
        ("cpu_count", "no CPU cap"),
        ("cpu_percent", "no CPU cap"),
        ("memswap_limit", "no swap limit"),
        ("blkio_config", "no disk limit"),
        ("storage_opt", "no storage limit"),
        ("security_opt", "custom profile or label"),
        (
            "security_opt",
            "`no-new-privileges` and the default seccomp profile already",
        ),
        ("runtime", "without the isolation"),
    ] {
        blocks_at_its_key(key);
        let d = detection(
            &[json!({ "name": "app", "image": pinned("example.com/app"), "not_carried": [key] })],
            None,
            None,
        );
        let m = plan(&d);
        assert!(
            fix_of(&m, "stack.key_unsupported").contains(why),
            "{key}: {}",
            fix_of(&m, "stack.key_unsupported")
        );
    }
}
