//! A node's running stack as a Compose file (spec 026, A-H05-17): what the node runs for a
//! workload, written by `crates/formats` so that plain engine tools run it elsewhere. Compose is
//! an export format here, never the runtime (decision 18).

use ever_one_formats::compose::{
    self, Condition, Dependency, Healthcheck, MountKind, Restart, Service, Ulimit, VolumeMount,
};
use ever_one_node_proto::runtime::{ProbeKind, ProbeSpec, ProcessSpec, Restart as NodeRestart};

/// `processes` (one workload's, as the node applied them) as a Compose file named `name`.
///
/// # Errors
/// The writer's (never for what a process holds).
pub(crate) fn compose(name: &str, processes: &[ProcessSpec]) -> Result<String, String> {
    let services: Vec<Service> = processes.iter().map(service).collect();
    compose::write(Some(name), &services).map_err(|e| e.to_string())
}

/// One process as a Compose service: reachable by its name on the file's network (its ports
/// exposed, none published), with its limits, restart policy, probe and runtime options.
fn service(p: &ProcessSpec) -> Service {
    let mut s = Service {
        name: p.process.clone(),
        image: Some(p.image.clone()),
        entrypoint: (!p.command.is_empty()).then(|| p.command.clone()),
        command: (!p.args.is_empty()).then(|| p.args.clone()),
        environment: p
            .env
            .iter()
            .map(|(k, v)| (k.clone(), Some(v.clone())))
            .collect(),
        expose: p.ports.iter().map(|port| port.port).collect(),
        replicas: (p.replicas != 1).then_some(p.replicas),
        cpus: (p.limits.cpu_millis > 0).then(|| f64::from(p.limits.cpu_millis) / 1000.0),
        memory_bytes: (p.limits.memory_mib > 0)
            .then(|| u64::from(p.limits.memory_mib) * 1024 * 1024),
        restart: Some(match p.restart {
            NodeRestart::Always => Restart::UnlessStopped,
            NodeRestart::OnFailure => Restart::OnFailure,
            NodeRestart::Never => Restart::No,
        }),
        user: p.user.clone(),
        healthcheck: p.readiness.as_ref().map(healthcheck),
        depends_on: p
            .depends_on
            .iter()
            .map(|d| Dependency {
                service: d.process.clone(),
                condition: if d.healthy {
                    Condition::Healthy
                } else {
                    Condition::Started
                },
            })
            .collect(),
        stop_grace_period_s: p.stop_grace_s,
        ..Service::default()
    };
    if let Some(r) = &p.runtime {
        s.cap_add.clone_from(&r.cap_add);
        s.sysctls.clone_from(&r.sysctls);
        s.devices.clone_from(&r.devices);
        s.shm_size = r.shm_mib.map(|mib| u64::from(mib) * 1024 * 1024);
        s.volumes = r
            .tmpfs
            .iter()
            .map(|t| VolumeMount {
                kind: MountKind::Tmpfs,
                source: None,
                target: t.path.clone(),
                read_only: false,
            })
            .collect();
        s.init = r.init;
        s.stop_signal.clone_from(&r.stop_signal);
        s.hostname.clone_from(&r.hostname);
        s.extra_hosts.clone_from(&r.extra_hosts);
        s.ulimits = r
            .ulimits
            .iter()
            .map(|(k, u)| {
                (
                    k.clone(),
                    Ulimit {
                        soft: u.soft,
                        hard: u.hard,
                    },
                )
            })
            .collect();
        s.read_only = r.read_only_root;
        s.privileged = r.privileged.then_some(true);
    }
    s
}

/// A readiness probe as a Compose health check (a shell one: an image may have `wget` or `curl`).
fn healthcheck(probe: &ProbeSpec) -> Healthcheck {
    let port = probe.port.unwrap_or(80);
    let test = match probe.kind {
        ProbeKind::Http => {
            let url = format!(
                "http://localhost:{port}{}",
                probe.path.as_deref().unwrap_or("/")
            );
            vec![
                "sh".into(),
                "-c".into(),
                format!("wget -qO- {url} >/dev/null || curl -fsS {url} >/dev/null"),
            ]
        }
        ProbeKind::Tcp => vec!["sh".into(), "-c".into(), format!("nc -z localhost {port}")],
        ProbeKind::Exec => probe.command.clone(),
    };
    Healthcheck {
        test,
        interval_s: Some(probe.period_s),
        timeout_s: Some(probe.timeout_s),
        retries: Some(probe.failure_threshold),
        start_period_s: None,
        disabled: false,
    }
}

#[cfg(test)]
mod tests {
    use ever_one_formats::compose::{Condition, MountKind, read_yaml};
    use ever_one_node_proto::runtime::{
        Limits, PortSpec, ProbeKind, ProbeSpec, ProcessSpec, RuntimeSpec, StartAfter, Tmpfs,
        network_name,
    };

    fn process(name: &str) -> ProcessSpec {
        ProcessSpec {
            volumes: Vec::new(),
            workspace: "ws_1".into(),
            project: "prj_1".into(),
            environment: "env_prod".into(),
            resource: "res_a".into(),
            process: name.into(),
            release: "rel_1".into(),
            image: format!("ghcr.io/acme/{name}@sha256:{}", "a".repeat(64)),
            command: vec![],
            args: vec!["serve".into(), "--port".into(), "8080".into()],
            env: [("MODE".to_owned(), "production".to_owned())].into(),
            ports: vec![PortSpec {
                name: "http".into(),
                port: 8080,
                protocol: "tcp".into(),
            }],
            limits: Limits {
                cpu_millis: 500,
                memory_mib: 256,
                ..Limits::default()
            },
            restart: ever_one_node_proto::runtime::Restart::Always,
            user: Some("1000".into()),
            template: None,
            spec_hash: None,
            replicas: 2,
            network: network_name("prj_1", "env_prod"),
            extra_networks: Vec::new(),
            app_aliases: Vec::new(),
            app_only: false,
            aliases: Vec::new(),
            readiness: None,
            liveness: None,
            runtime: None,
            rollout: None,
            stop_grace_s: Some(30),
            depends_on: vec![],
            secret_env: vec![],
            metrics: None,
            files: vec![],
        }
    }

    /// A-H05-17: a running stack exports as a Compose file the reader reads back to the same
    /// services: images, arguments, environment, ports, limits, replicas, start order, probes,
    /// runtime options.
    #[test]
    fn a_running_stack_exports_as_a_compose_file() {
        let mut web = process("web");
        web.readiness = Some(ProbeSpec {
            kind: ProbeKind::Http,
            port: Some(8080),
            path: Some("/ready".into()),
            command: vec![],
            period_s: 10,
            timeout_s: 2,
            failure_threshold: 3,
        });
        web.depends_on = vec![StartAfter {
            process: "db".into(),
            healthy: true,
        }];
        web.runtime = Some(RuntimeSpec {
            tmpfs: vec![Tmpfs {
                path: "/scratch".into(),
                size_mib: 8,
                ..Tmpfs::default()
            }],
            init: Some(true),
            ..RuntimeSpec::default()
        });
        let db = process("db");
        let text = super::compose("res_a", &[web, db]).unwrap();
        let read = read_yaml(&text).unwrap();
        assert_eq!(read.name.as_deref(), Some("res_a"));
        let web = read.services.iter().find(|s| s.name == "web").unwrap();
        assert!(
            web.image
                .as_deref()
                .unwrap()
                .starts_with("ghcr.io/acme/web@sha256:")
        );
        assert_eq!(web.command.as_deref().unwrap(), ["serve", "--port", "8080"]);
        assert_eq!(web.environment["MODE"].as_deref(), Some("production"));
        assert_eq!(web.expose, [8080]);
        assert!(web.ports.is_empty(), "nothing published");
        assert_eq!(
            (web.replicas, web.cpus, web.memory_bytes),
            (Some(2), Some(0.5), Some(256 * 1024 * 1024))
        );
        assert_eq!(web.depends_on[0].condition, Condition::Healthy);
        let check = web.healthcheck.as_ref().unwrap();
        assert!(check.test.join(" ").contains("http://localhost:8080/ready"));
        assert_eq!(web.volumes[0].kind, MountKind::Tmpfs);
        assert_eq!(web.init, Some(true));
        assert!(
            read.findings
                .iter()
                .all(|f| f.kind != ever_one_formats::FindingKind::Unsupported),
            "{:?}",
            read.findings
        );
    }
}
