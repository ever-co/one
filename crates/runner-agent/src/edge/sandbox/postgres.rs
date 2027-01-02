//! Scenario 7 (spec 027 / H06 decision 16): a TLS Postgres on a node port, reached by `psql` with
//! `sslmode=verify-full` through the agent's edge on a real Caddy with the layer-4 module. Postgres
//! (`EDGE_SANDBOX_POSTGRES_IMAGE`, pinned in `versions.env`) ends TLS itself with a certificate for
//! `db.sandbox.test`, and two routes reach it:
//!
//! - **passthrough by SNI** (how H14 exposes a database): the edge reads the name from the TLS
//!   handshake, so the client starts TLS at once (`sslnegotiation=direct`, libpq 17 and later). A
//!   client that asks for TLS the classic way (Postgres's `SSLRequest` preamble first) sends no
//!   name to route by, and the edge closes the connection; so does one naming another host.
//! - **no TLS at the edge, a port of its own**: the edge passes bytes, Postgres asks for TLS after
//!   its preamble, and any libpq connects; `verify-full` still refuses a name the certificate does
//!   not hold.
//!
//! The node ports go through the agent's edge with its host firewall (the sandbox has
//! no firewall of its own, so a recording one): exactly the two are let in, and both close once
//! the routes go. Runs with `EDGE_SANDBOX_EDGE_IMAGE` (the layer-4 module) and the Postgres image.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use ever_one_edge_api::{EdgeState, L4Protocol, L4Route, L4Tls, ProxyProtocol, Upstream};
use ever_one_node_proto::runtime::{Limits, Restart, RuntimeSpec};

use super::{Sandbox, TestCa, sandbox};
use crate::edge::firewall::{Firewall, Opened, Port, Ports};
use crate::edge::{Edge, Resolve};
use crate::engine::docker::DockerEngine;
use crate::engine::{ContainerSpec, Engine as _, HOST_NETWORK};

/// The name Postgres's certificate holds.
const HOST: &str = "db.sandbox.test";

/// The process the routes name, which [`Postgres`] resolves.
const PROCESS: &str = "res_db/postgres";

/// A host firewall that records what it lets in.
#[derive(Default)]
struct Recorded(Mutex<BTreeSet<Port>>);

impl Recorded {
    fn open_ports(&self) -> BTreeSet<Port> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

#[async_trait]
impl Firewall for Recorded {
    async fn open(&self, port: Port) -> Result<Opened, String> {
        let added = self
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(port);
        Ok(if added {
            Opened::Added
        } else {
            Opened::AlreadyOpen
        })
    }

    async fn close(&self, port: Port) -> Result<(), String> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&port);
        Ok(())
    }
}

/// Postgres on this machine's `port`, the one ready replica of [`PROCESS`].
struct Postgres {
    port: u16,
}

#[async_trait]
impl Resolve for Postgres {
    async fn addresses(&self, key: &str, port: u16) -> Vec<String> {
        if key == PROCESS && port == self.port {
            vec![format!("127.0.0.1:{port}")]
        } else {
            Vec::new()
        }
    }
}

fn route(id: &str, node_port: u16, tls: L4Tls, hosts: &[&str], postgres: u16) -> L4Route {
    L4Route {
        id: id.into(),
        node_port,
        protocol: L4Protocol::Tcp,
        tls,
        hosts: hosts.iter().map(|h| (*h).to_owned()).collect(),
        ip_allow: Vec::new(),
        proxy_protocol: ProxyProtocol::None,
        upstreams: vec![Upstream {
            process: PROCESS.into(),
            port: postgres,
            address: None,
        }],
        health: None,
    }
}

/// A container of the sandbox on the host's network, as `postgres`, from `image`.
fn container(
    sandbox: &Sandbox,
    name: &str,
    image: &str,
    script: &str,
    env: BTreeMap<String, String>,
    restart: Restart,
) -> ContainerSpec {
    ContainerSpec {
        name: format!("{}-{name}", sandbox.name),
        image: image.into(),
        entrypoint: vec!["sh".into(), "-c".into(), script.into()],
        args: Vec::new(),
        env,
        labels: BTreeMap::from([("ever.sandbox".into(), sandbox.name.clone())]),
        network: HOST_NETWORK.into(),
        alias: String::new(),
        extra_networks: Vec::new(),
        aliases: Vec::new(),
        user: Some("postgres".into()),
        limits: Limits::default(),
        restart,
        runtime: RuntimeSpec::default(),
        mounts: Vec::new(),
        throttles: Vec::new(),
    }
}

/// Removes the containers named `name` (left by an earlier run, or done with).
async fn remove(engine: &DockerEngine, name: &str) {
    for c in engine.containers().await.unwrap_or_default() {
        if c.name == name {
            let _ = engine.stop(&c.id, 2).await;
            let _ = engine.remove(&c.id).await;
        }
    }
}

/// Starts Postgres on `port` with `certificate` (its chain and key), initialised with
/// `password`; returns once it takes TCP connections.
async fn start_postgres(
    sandbox: &Sandbox,
    engine: &DockerEngine,
    image: &str,
    port: u16,
    chain: &str,
    key: &str,
    password: &str,
) {
    // The entrypoint initialises the cluster as `postgres` (no capability needed) and starts
    // it on PGPORT with the certificate written first.
    let script = "set -e; mkdir -p /tmp/tls; printf '%s' \"$TLS_CHAIN\" > /tmp/tls/server.crt; \
                  printf '%s' \"$TLS_KEY\" > /tmp/tls/server.key; chmod 600 /tmp/tls/server.key; \
                  exec docker-entrypoint.sh postgres -c listen_addresses=127.0.0.1 -c ssl=on \
                  -c ssl_cert_file=/tmp/tls/server.crt -c ssl_key_file=/tmp/tls/server.key";
    let env = BTreeMap::from([
        ("PGDATA".into(), "/tmp/pgdata".into()),
        ("PGPORT".into(), port.to_string()),
        ("POSTGRES_PASSWORD".into(), password.into()),
        ("TLS_CHAIN".into(), chain.into()),
        ("TLS_KEY".into(), key.into()),
    ]);
    let spec = container(sandbox, "postgres", image, script, env, Restart::Never);
    remove(engine, &spec.name).await;
    let id = engine.create(&spec).await.unwrap();
    engine.start(&id).await.unwrap();
    let address = format!("127.0.0.1:{port}");
    for _ in 0..120 {
        if crate::engine::tcp_check(&address, Duration::from_secs(1)).await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    let logs = engine.logs(&id, None, Some(40)).await.unwrap_or_default();
    let text: Vec<String> = logs.into_iter().map(|l| l.text).collect();
    panic!("Postgres did not listen on {address}:\n{}", text.join("\n"));
}

/// `psql` in the sandbox, as `postgres` with the cluster's password, trusting the test CA.
struct Psql<'a> {
    sandbox: &'a Sandbox,
    engine: &'a DockerEngine,
    image: &'a str,
    password: &'a str,
    ca: &'a str,
}

impl Psql<'_> {
    /// What `psql` with `conninfo` said, and whether it succeeded: the query names the transport
    /// the server sees.
    async fn run(&self, conninfo: &str) -> (bool, String) {
        let script = "printf '%s' \"$CA\" > /tmp/ca.pem && exec psql \"$CONNINFO\" -tAc \
                      \"select 'scenario 7 over ' || case when ssl then 'tls' else 'plain' end \
                      from pg_stat_ssl where pid = pg_backend_pid()\"";
        let env = BTreeMap::from([
            ("CA".into(), self.ca.into()),
            (
                "CONNINFO".into(),
                format!(
                    "{conninfo} user=postgres dbname=postgres sslrootcert=/tmp/ca.pem \
                     connect_timeout=5"
                ),
            ),
            ("PGPASSWORD".into(), self.password.into()),
        ]);
        let spec = container(
            self.sandbox,
            "psql",
            self.image,
            script,
            env,
            Restart::Never,
        );
        let engine = self.engine;
        remove(engine, &spec.name).await;
        let id = engine.create(&spec).await.unwrap();
        engine.start(&id).await.unwrap();
        let mut exit = None;
        for _ in 0..150 {
            let c = engine
                .containers()
                .await
                .unwrap_or_default()
                .into_iter()
                .find(|c| c.id == id);
            if let Some(c) = c.filter(|c| c.state == "exited") {
                exit = c.exit_code;
                break;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        let logs = engine.logs(&id, None, Some(40)).await.unwrap_or_default();
        let text: Vec<String> = logs.into_iter().map(|l| l.text).collect();
        remove(engine, &spec.name).await;
        (
            exit == Some(0),
            text.join(
                "
",
            ),
        )
    }
}

/// Scenario 7 (decision 16): `psql` with `sslmode=verify-full` reaches a TLS Postgres on a node
/// port, by SNI with passthrough and on a port of its own without TLS at the edge; the node
/// ports are let in through the host firewall and closed once the routes go.
#[tokio::test]
async fn scenario_7_psql_verify_full_reaches_a_tls_postgres_on_a_node_port() {
    let Some(sandbox) = sandbox() else { return };
    let image = std::env::var("EDGE_SANDBOX_POSTGRES_IMAGE").unwrap_or_default();
    if sandbox.edge_image.is_none() || image.is_empty() {
        return;
    }
    let engine = Sandbox::engine();
    engine.pull(&image).await.unwrap();
    // The layer-4 scenarios' ports: base + 206 and 207 (`up.sh`), and Postgres on base + 208.
    let (sni_port, own_port, postgres) = (
        sandbox.http_port + 126,
        sandbox.http_port + 127,
        sandbox.http_port + 128,
    );
    let ca = TestCa::new();
    let certificate = ca.certificate("db", &[HOST]);
    let password = ulid::Ulid::new().to_string();
    start_postgres(
        &sandbox,
        &engine,
        &image,
        postgres,
        &certificate.chain_pem,
        &certificate.key_pem,
        &password,
    )
    .await;

    let firewall = Arc::new(Recorded::default());
    let edge = Edge::new(
        sandbox.caddy().await,
        Arc::new(Postgres { port: postgres }),
        None,
    )
    .with_ports(Arc::new(Ports::new(firewall.clone(), None, None)));
    let state = EdgeState {
        generation: 1,
        l4_routes: vec![
            route(
                "res_db/sql",
                sni_port,
                L4Tls::Passthrough,
                &[HOST],
                postgres,
            ),
            route("res_db/sql-own-port", own_port, L4Tls::None, &[], postgres),
        ],
        ..EdgeState::default()
    };
    edge.apply_scoped(Some("env/db"), &state).await.unwrap();
    let tcp = |port| Port {
        port,
        protocol: L4Protocol::Tcp,
    };
    assert_eq!(
        firewall.open_ports(),
        BTreeSet::from([tcp(sni_port), tcp(own_port)]),
        "exactly the node ports, through the host firewall"
    );

    let ca_pem = ca.0.pem();
    let psql = Psql {
        sandbox: &sandbox,
        engine: &engine,
        image: &image,
        password: &password,
        ca: &ca_pem,
    };
    let at = |host: &str, port: u16, rest: &str| {
        format!("host={host} hostaddr=127.0.0.1 port={port} sslmode=verify-full {rest}")
    };

    // Passthrough by SNI: TLS from the first byte, Postgres's own certificate verified.
    let (ok, said) = psql.run(&at(HOST, sni_port, "sslnegotiation=direct")).await;
    assert!(ok && said.contains("scenario 7 over tls"), "{said}");
    // The classic preamble carries no name: the edge has nothing to route by.
    let (ok, said) = psql.run(&at(HOST, sni_port, "")).await;
    assert!(
        !ok,
        "a client without direct TLS is not routed by name: {said}"
    );
    // Another name has no route on that port.
    let (ok, said) = psql
        .run(&at("other.sandbox.test", sni_port, "sslnegotiation=direct"))
        .await;
    assert!(!ok, "another name: {said}");

    // A port of its own, no TLS at the edge: Postgres asks for TLS after its preamble.
    let (ok, said) = psql.run(&at(HOST, own_port, "")).await;
    assert!(ok && said.contains("scenario 7 over tls"), "{said}");
    // verify-full checks the name the certificate holds.
    let (ok, said) = psql.run(&at("other.sandbox.test", own_port, "")).await;
    assert!(
        !ok && said.contains("does not match"),
        "a name the certificate does not hold: {said}"
    );

    // The routes go: their node ports close in the firewall.
    let gone = EdgeState {
        generation: 2,
        ..EdgeState::default()
    };
    edge.apply_scoped(Some("env/db"), &gone).await.unwrap();
    assert!(firewall.open_ports().is_empty());
    remove(&engine, &format!("{}-postgres", sandbox.name)).await;
}
