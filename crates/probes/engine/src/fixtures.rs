//! An engine as the tests see it: the answers of a Docker Engine API on a small server.
//!
//! - the Compose project `shop` (in `/srv/shop`): `web` (router labels, two hosts and a path
//!   prefix), `worker`, and the database `db` (Postgres, a named volume, a published port bound
//!   to loopback, a health check);
//! - `legacy-site`, a standalone container that has exited (a bind mount, an anonymous volume, a
//!   tmpfs, configured bindings only);
//! - `ever-api`, a container Ever One manages (`ever.managed=true`), with caddy labels;
//! - `flaky-cron`, a standalone container that keeps restarting, on the host's network.
//!
//! The secrets below are planted in environments, command lines and labels; no test may find
//! them in an item.

use serde_json::{Value, json};

use crate::api::FakeEngine;

/// The database password, in `POSTGRES_PASSWORD` and inside `DATABASE_URL`.
pub(crate) const DB_PASSWORD: &str = "hunter2-pg-Zq81";
/// The cache password, inside `REDIS_URL` and on a command line.
pub(crate) const CACHE_PASSWORD: &str = "s3cret-cache-Mw55";
/// A worker token, on a command line given to `sh -c`.
pub(crate) const WORKER_TOKEN: &str = "tok-worker-9f8e";
/// The hash of a basic-auth user, in a router middleware label.
pub(crate) const AUTH_HASH: &str = "$apr1$H6uskkkW$IgXLP6ewTrSuBkTrqE8wj/";
/// A deploy credential, in the user-info of an image label's URL.
pub(crate) const DEPLOY_CREDENTIAL: &str = "deploy:ghp_Fx77";

/// Every planted secret.
pub(crate) const SECRETS: &[&str] = &[
    DB_PASSWORD,
    CACHE_PASSWORD,
    WORKER_TOKEN,
    AUTH_HASH,
    DEPLOY_CREDENTIAL,
];

/// The full id of container or volume number `n` (64 hexadecimal characters).
pub(crate) fn id(n: u8) -> String {
    format!("{n:02x}").repeat(32)
}

/// What a fixture container is.
struct Spec {
    n: u8,
    name: &'static str,
    image: &'static str,
    status: &'static str,
    labels: Value,
    env: Value,
    entrypoint: Value,
    cmd: Value,
    exposed: &'static [&'static str],
    /// `NetworkSettings.Ports` (bindings in force).
    live_ports: Value,
    /// `HostConfig.PortBindings` (bindings configured).
    bindings: Value,
    mounts: Value,
    tmpfs: Value,
    networks: &'static [&'static str],
    restart: &'static str,
    user: &'static str,
    health: Option<&'static str>,
}

impl Spec {
    fn new(n: u8, name: &'static str, image: &'static str, status: &'static str) -> Self {
        Self {
            n,
            name,
            image,
            status,
            labels: json!({}),
            env: json!(["PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin"]),
            entrypoint: Value::Null,
            cmd: Value::Null,
            exposed: &[],
            live_ports: json!({}),
            bindings: json!({}),
            mounts: json!([]),
            tmpfs: Value::Null,
            networks: &["bridge"],
            restart: "",
            user: "",
            health: None,
        }
    }

    fn running(&self) -> bool {
        self.status == "running"
    }

    /// The answer of `GET /containers/<id>/json`.
    fn inspect(&self) -> Value {
        let exposed: serde_json::Map<String, Value> = self
            .exposed
            .iter()
            .map(|p| ((*p).to_owned(), json!({})))
            .collect();
        let networks: serde_json::Map<String, Value> = self
            .networks
            .iter()
            .enumerate()
            .map(|(i, name)| {
                let ip = if self.running() {
                    format!("172.20.0.{}", i + 2)
                } else {
                    String::new()
                };
                (
                    (*name).to_owned(),
                    json!({
                        "Aliases": [self.name],
                        "NetworkID": id(200 + u8::try_from(i).unwrap()),
                        "EndpointID": if self.running() { id(150) } else { String::new() },
                        "Gateway": "172.20.0.1",
                        "IPAddress": ip,
                        "IPPrefixLen": 16,
                        "MacAddress": "02:42:ac:14:00:02",
                    }),
                )
            })
            .collect();
        let mut state = json!({
            "Status": self.status,
            "Running": self.running(),
            "Paused": false,
            "Restarting": self.status == "restarting",
            "OOMKilled": false,
            "Dead": false,
            "Pid": if self.running() { 48213 } else { 0 },
            "ExitCode": if self.status == "exited" { 137 } else { 0 },
            "Error": "",
            "StartedAt": "2026-11-12T08:14:03.512330917Z",
            "FinishedAt": "0001-01-01T00:00:00Z",
        });
        if let Some(health) = self.health {
            state["Health"] = json!({
                "Status": health,
                "FailingStreak": 0,
                "Log": [{"Start": "2026-11-13T09:00:00Z", "End": "2026-11-13T09:00:01Z", "ExitCode": 0, "Output": "accepting connections"}],
            });
        }
        json!({
            "Id": id(self.n),
            "Created": "2026-10-02T17:41:09.123456789Z",
            "Path": self.entrypoint.get(0).or_else(|| self.cmd.get(0)).cloned().unwrap_or(Value::Null),
            "Args": [],
            "State": state,
            "Image": format!("sha256:{}", id(self.n + 100)),
            "ResolvConfPath": format!("/var/lib/docker/containers/{}/resolv.conf", id(self.n)),
            "Name": format!("/{}", self.name),
            "RestartCount": if self.status == "restarting" { 412 } else { 0 },
            "Driver": "overlay2",
            "Platform": "linux",
            "HostConfig": {
                "NetworkMode": self.networks.first().copied().unwrap_or("bridge"),
                "PortBindings": self.bindings,
                "RestartPolicy": {"Name": self.restart, "MaximumRetryCount": 0},
                "Tmpfs": self.tmpfs,
                "Memory": 0,
            },
            "Mounts": self.mounts,
            "Config": {
                "Hostname": &id(self.n)[..12],
                "User": self.user,
                "ExposedPorts": if self.exposed.is_empty() { Value::Null } else { Value::Object(exposed) },
                "Env": self.env,
                "Cmd": self.cmd,
                "Healthcheck": if self.health.is_some() { json!({"Test": ["CMD-SHELL", "pg_isready -U shop"]}) } else { Value::Null },
                "Image": self.image,
                "Entrypoint": self.entrypoint,
                "Labels": self.labels,
                "WorkingDir": "",
            },
            "NetworkSettings": {
                "SandboxKey": format!("/var/run/docker/netns/{}", &id(self.n)[..12]),
                "Ports": if self.running() { self.live_ports.clone() } else { json!({}) },
                "Networks": networks,
            },
        })
    }

    /// The entry of `GET /containers/json?all=1`.
    fn summary(&self) -> Value {
        let ports: Vec<Value> = self
            .exposed
            .iter()
            .map(|spec| {
                let (port, proto) = spec.split_once('/').unwrap();
                json!({"PrivatePort": port.parse::<u16>().unwrap(), "Type": proto})
            })
            .collect();
        json!({
            "Id": id(self.n),
            "Names": [format!("/{}", self.name)],
            "Image": self.image,
            "ImageID": format!("sha256:{}", id(self.n + 100)),
            "Command": "docker-entrypoint.sh",
            "Created": 1_790_000_000_u64,
            "Ports": ports,
            "Labels": self.labels,
            "State": self.status,
            "Status": if self.running() { "Up 2 hours" } else { "Exited (137) 3 days ago" },
            "HostConfig": {"NetworkMode": self.networks.first().copied().unwrap_or("bridge")},
            "Mounts": self.mounts,
            "NetworkSettings": {"Networks": self.networks.iter().map(|n| ((*n).to_owned(), json!({}))).collect::<serde_json::Map<_, _>>()},
        })
    }
}

/// The Compose labels of service `service` of the project `shop`.
fn compose_labels(service: &str, number: u32) -> Value {
    json!({
        "com.docker.compose.project": "shop",
        "com.docker.compose.service": service,
        "com.docker.compose.container-number": number.to_string(),
        "com.docker.compose.oneoff": "False",
        "com.docker.compose.project.working_dir": "/srv/shop",
        "com.docker.compose.project.config_files": "/srv/shop/compose.yaml,/srv/shop/compose.prod.yaml",
        "com.docker.compose.config-hash": "9b1c4e0d2a7f",
        "com.docker.compose.version": "2.29.7",
        "com.docker.compose.depends_on": "",
    })
}

/// Merges the object `extra` into the object `base`.
fn merged(mut base: Value, extra: &Value) -> Value {
    if let (Some(base), Some(extra)) = (base.as_object_mut(), extra.as_object()) {
        for (key, value) in extra {
            base.insert(key.clone(), value.clone());
        }
    }
    base
}

/// Every fixture container.
fn specs() -> Vec<Spec> {
    let mut specs = shop();
    specs.extend(others());
    specs
}

/// The three services of the Compose project `shop`.
fn shop() -> Vec<Spec> {
    let mut web = Spec::new(1, "shop-web-1", "ghcr.io/acme/shop-web:1.4.2", "running");
    web.labels = merged(
        compose_labels("web", 1),
        &json!({
            "traefik.enable": "true",
            "traefik.docker.network": "proxy",
            "traefik.http.routers.shop.rule": "(Host(`shop.example.com`) || Host(`www.shop.example.com`)) && PathPrefix(`/store`)",
            "traefik.http.routers.shop.entrypoints": "websecure",
            "traefik.http.routers.shop.tls.certresolver": "le",
            "traefik.http.routers.shop.middlewares": "shop-auth",
            "traefik.http.routers.shop.service": "shop-svc",
            "traefik.http.services.shop-svc.loadbalancer.server.port": "8080",
            "traefik.http.middlewares.shop-auth.basicauth.users": format!("admin:{AUTH_HASH}"),
            "org.opencontainers.image.source": format!("https://{DEPLOY_CREDENTIAL}@github.com/acme/shop-web"),
            "org.opencontainers.image.version": "1.4.2",
            "com.example.team": "storefront",
            "maintainer": "ops@example.com",
        }),
    );
    web.env = json!([
        "PATH=/usr/local/bin:/usr/bin:/bin",
        "NODE_ENV=production",
        "PORT=8080",
        format!("DATABASE_URL=postgres://shop:{DB_PASSWORD}@db:5432/shop"),
        "SESSION_SECRET=4b1d7c0e",
    ]);
    web.cmd = json!(["node", "server.js"]);
    web.exposed = &["8080/tcp"];
    web.networks = &["proxy", "shop_default"];
    web.restart = "unless-stopped";
    web.user = "node";

    let mut worker = Spec::new(2, "shop-worker-1", "ghcr.io/acme/shop-web:1.4.2", "running");
    worker.labels = compose_labels("worker", 1);
    worker.env = json!([
        "NODE_ENV=production",
        format!("REDIS_URL=redis://:{CACHE_PASSWORD}@cache:6379/0"),
    ]);
    worker.entrypoint = json!(["sh", "-c"]);
    worker.cmd = json!([format!(
        "exec node worker.js --api-token {WORKER_TOKEN} --queue default"
    )]);
    worker.exposed = &["8080/tcp"];
    worker.networks = &["shop_backend", "shop_default"];
    worker.restart = "unless-stopped";
    worker.user = "node";

    let mut db = Spec::new(3, "shop-db-1", "postgres:16.4", "running");
    db.labels = compose_labels("db", 1);
    db.env = json!([
        format!("POSTGRES_PASSWORD={DB_PASSWORD}"),
        "POSTGRES_USER=shop",
        "POSTGRES_DB=shop",
        "PGDATA=/var/lib/postgresql/data/pgdata",
        "PATH=/usr/lib/postgresql/16/bin:/usr/bin:/bin",
    ]);
    db.entrypoint = json!(["docker-entrypoint.sh"]);
    db.cmd = json!(["postgres", "-c", "shared_buffers=256MB"]);
    db.exposed = &["5432/tcp"];
    db.live_ports = json!({"5432/tcp": [{"HostIp": "127.0.0.1", "HostPort": "5432"}]});
    db.bindings = json!({"5432/tcp": [{"HostIp": "127.0.0.1", "HostPort": "5432"}]});
    db.mounts = json!([{
        "Type": "volume", "Name": "shop_pgdata",
        "Source": "/var/lib/docker/volumes/shop_pgdata/_data",
        "Destination": "/var/lib/postgresql/data", "Driver": "local",
        "Mode": "z", "RW": true, "Propagation": ""
    }]);
    db.networks = &["shop_backend"];
    db.restart = "unless-stopped";
    db.health = Some("healthy");

    vec![web, worker, db]
}

/// The containers outside the project: standalone, managed, restarting.
fn others() -> Vec<Spec> {
    let mut legacy = Spec::new(4, "legacy-site", "nginx:1.27", "exited");
    legacy.exposed = &["80/tcp"];
    legacy.bindings =
        json!({"80/tcp": [{"HostIp": "", "HostPort": "8081"}, {"HostIp": "", "HostPort": "8081"}]});
    legacy.mounts = json!([
        {"Type": "bind", "Source": "/srv/legacy/html", "Destination": "/usr/share/nginx/html", "Mode": "ro", "RW": false, "Propagation": "rprivate"},
        {"Type": "volume", "Name": id(0xaa), "Source": format!("/var/lib/docker/volumes/{}/_data", id(0xaa)), "Destination": "/var/cache/nginx", "Driver": "local", "Mode": "", "RW": true, "Propagation": ""}
    ]);
    legacy.tmpfs = json!({"/run": "rw,noexec,nosuid,size=65536k"});
    legacy.entrypoint = json!(["/docker-entrypoint.sh"]);
    legacy.cmd = json!(["nginx", "-g", "daemon off;"]);

    let mut api = Spec::new(5, "ever-api", "ghcr.io/acme/api:2.0.0", "running");
    api.labels = json!({
        "ever.managed": "true",
        "ever.sh": "api",
        "caddy": "api.example.com, www.api.example.com",
        "caddy.reverse_proxy": "{{upstreams 3000}}",
        "caddy_1": "http://status.example.com",
        "caddy_1.reverse_proxy": "status:9000",
    });
    api.exposed = &["3000/tcp"];
    api.cmd = json!(["/app/api", "--port", "3000"]);
    api.mounts = json!([{
        "Type": "volume", "Name": "ever-api-data", "Source": "/var/lib/docker/volumes/ever-api-data/_data",
        "Destination": "/data", "Driver": "local", "Mode": "z", "RW": true, "Propagation": ""
    }]);
    api.networks = &["proxy"];
    api.restart = "always";

    let mut flaky = Spec::new(6, "flaky-cron", "alpine:3.20", "restarting");
    flaky.cmd = json!([
        "sh",
        "-c",
        format!("redis-server --requirepass {CACHE_PASSWORD}")
    ]);
    flaky.networks = &["host"];
    flaky.restart = "always";

    vec![legacy, api, flaky]
}

/// The answer of `GET /volumes`.
fn volumes() -> Value {
    json!({
        "Volumes": [
            {"Name": "shop_pgdata", "Driver": "local", "Mountpoint": "/var/lib/docker/volumes/shop_pgdata/_data",
             "Labels": {"com.docker.compose.project": "shop", "com.docker.compose.volume": "pgdata", "com.docker.compose.version": "2.29.7"},
             "Scope": "local", "CreatedAt": "2026-10-02T17:41:08Z", "Options": null},
            {"Name": id(0xaa), "Driver": "local", "Mountpoint": format!("/var/lib/docker/volumes/{}/_data", id(0xaa)),
             "Labels": null, "Scope": "local", "CreatedAt": "2026-09-01T10:00:00Z"},
            {"Name": id(0xbb), "Driver": "local", "Mountpoint": format!("/var/lib/docker/volumes/{}/_data", id(0xbb)),
             "Labels": {"com.docker.volume.anonymous": ""}, "Scope": "local", "CreatedAt": "2026-08-01T10:00:00Z"},
            {"Name": "backups", "Driver": "local", "Mountpoint": "/var/lib/docker/volumes/backups/_data",
             "Labels": {}, "Scope": "local", "CreatedAt": "2026-07-01T10:00:00Z"},
            {"Name": "ever-api-data", "Driver": "local", "Mountpoint": "/var/lib/docker/volumes/ever-api-data/_data",
             "Labels": {"ever.managed": "true"}, "Scope": "local", "CreatedAt": "2026-11-01T10:00:00Z"}
        ],
        "Warnings": null
    })
}

/// The answer of `GET /networks`.
fn networks() -> Value {
    let builtin = |name: &str, driver: &str, subnet: Option<&str>| {
        json!({
            "Name": name, "Id": id(210), "Created": "2026-01-01T00:00:00Z", "Scope": "local",
            "Driver": driver, "EnableIPv6": false,
            "IPAM": {"Driver": "default", "Config": subnet.map_or_else(Vec::new, |s| vec![json!({"Subnet": s, "Gateway": "172.17.0.1"})])},
            "Internal": false, "Attachable": false, "Ingress": false, "Containers": {}, "Options": {}, "Labels": {}
        })
    };
    json!([
        builtin("bridge", "bridge", Some("172.17.0.0/16")),
        builtin("host", "host", None),
        builtin("none", "null", None),
        {"Name": "shop_default", "Id": id(201), "Scope": "local", "Driver": "bridge", "EnableIPv6": false,
         "IPAM": {"Driver": "default", "Config": [{"Subnet": "172.20.0.0/16", "Gateway": "172.20.0.1"}]},
         "Internal": false, "Attachable": false, "Containers": {},
         "Labels": {"com.docker.compose.network": "default", "com.docker.compose.project": "shop"}},
        {"Name": "shop_backend", "Id": id(202), "Scope": "local", "Driver": "bridge", "EnableIPv6": false,
         "IPAM": {"Driver": "default", "Config": [{"Subnet": "172.21.0.0/16", "Gateway": "172.21.0.1"}]},
         "Internal": true, "Attachable": false, "Containers": {},
         "Labels": {"com.docker.compose.network": "backend", "com.docker.compose.project": "shop"}},
        {"Name": "proxy", "Id": id(203), "Scope": "local", "Driver": "bridge", "EnableIPv6": true,
         "IPAM": {"Driver": "default", "Config": [{"Subnet": "fd00:30::/64"}, {"Subnet": "172.30.0.0/24", "Gateway": "172.30.0.1"}]},
         "Internal": false, "Attachable": true, "Containers": {}, "Labels": {}}
    ])
}

/// The engine, answering every path the probe reads.
pub(crate) fn engine() -> FakeEngine {
    let specs = specs();
    let mut engine = FakeEngine::default()
        .with(
            "/version",
            json!({
                "Platform": {"Name": "Docker Engine - Community"},
                "Version": "27.3.1", "ApiVersion": "1.47", "MinAPIVersion": "1.24",
                "Os": "linux", "Arch": "amd64", "KernelVersion": "6.1.0-25-amd64"
            }),
        )
        .with(
            "/containers/json?all=1",
            Value::Array(specs.iter().map(Spec::summary).collect()),
        )
        .with("/volumes", volumes())
        .with("/networks", networks());
    for spec in &specs {
        engine = engine.with(&format!("/containers/{}/json", id(spec.n)), spec.inspect());
    }
    engine
}

/// The list entry and the inspection of the fixture container `name`.
pub(crate) fn container(name: &str) -> (Value, Value) {
    let spec = specs().into_iter().find(|spec| spec.name == name).unwrap();
    (spec.summary(), spec.inspect())
}
