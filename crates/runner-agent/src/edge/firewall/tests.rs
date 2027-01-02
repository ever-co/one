use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use ever_one_edge_api::fake::FakeEdge;
use ever_one_edge_api::{EdgeState, L4Protocol, L4Route, L4Tls, ProxyProtocol, Upstream};

use super::{Exec, Firewall, HostFirewall, Opened, Port, Ports, Ran, node_ports};
use crate::artefacts::{Kind, Ledger};
use crate::edge::{Edge, Resolve};

fn tcp(port: u16) -> Port {
    Port {
        port,
        protocol: L4Protocol::Tcp,
    }
}

fn udp(port: u16) -> Port {
    Port {
        port,
        protocol: L4Protocol::Udp,
    }
}

fn temp_dir(what: &str) -> std::path::PathBuf {
    std::env::temp_dir().join(format!("ever-one-{what}-{}", ulid::Ulid::new()))
}

/// A host whose firewall is `ufw`, `firewalld` or neither, with its rules; every command it ran.
#[derive(Default)]
struct Host {
    tool: &'static str,
    rules: Mutex<BTreeSet<String>>,
    ran: Mutex<Vec<String>>,
    /// `ufw allow` fails.
    refuse: AtomicBool,
}

impl Host {
    fn new(tool: &'static str, rules: &[&str]) -> Self {
        Self {
            tool,
            rules: Mutex::new(rules.iter().map(|r| (*r).to_owned()).collect()),
            ..Self::default()
        }
    }

    fn rules(&self) -> BTreeSet<String> {
        self.rules
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn ran(&self) -> Vec<String> {
        std::mem::take(&mut *self.ran.lock().unwrap_or_else(PoisonError::into_inner))
    }
}

#[expect(
    clippy::unnecessary_wraps,
    reason = "every arm of the fake host answers an `Option`: `None` is a missing program"
)]
fn ran(success: bool, out: &str) -> Option<Ran> {
    Some(Ran {
        success,
        out: out.into(),
    })
}

#[async_trait]
impl Exec for Host {
    async fn run(&self, argv: &[&str]) -> Option<Ran> {
        self.ran
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(argv.join(" "));
        let mut rules = self.rules.lock().unwrap_or_else(PoisonError::into_inner);
        match (self.tool, argv) {
            ("ufw", ["ufw", "version"]) => ran(true, "ufw 0.36.2"),
            ("ufw", ["ufw", "allow", rule]) if self.refuse.load(Ordering::SeqCst) => {
                ran(false, &format!("ERROR: could not add {rule}"))
            }
            ("ufw", ["ufw", "allow", rule]) => {
                if rules.insert((*rule).to_owned()) {
                    ran(true, "Rule added\nRule added (v6)\n")
                } else {
                    ran(
                        true,
                        "Skipping adding existing rule\nSkipping adding existing rule (v6)\n",
                    )
                }
            }
            ("ufw", ["ufw", "delete", "allow", rule]) => {
                if rules.remove(*rule) {
                    ran(true, "Rule deleted\nRule deleted (v6)\n")
                } else {
                    ran(false, "Could not delete non-existent rule\n")
                }
            }
            ("firewalld", ["firewall-cmd", "--state"]) => ran(true, "running\n"),
            ("firewalld", ["firewall-cmd", query]) if query.starts_with("--query-port=") => {
                let rule = query.trim_start_matches("--query-port=");
                ran(rules.contains(rule), "")
            }
            ("firewalld", ["firewall-cmd", "--permanent", add])
                if add.starts_with("--add-port=") =>
            {
                rules.insert(add.trim_start_matches("--add-port=").to_owned());
                ran(true, "success\n")
            }
            ("firewalld", ["firewall-cmd", "--permanent", remove])
                if remove.starts_with("--remove-port=") =>
            {
                rules.remove(remove.trim_start_matches("--remove-port="));
                ran(true, "success\n")
            }
            ("firewalld", ["firewall-cmd", _]) => ran(true, "success\n"),
            // A program the host does not have, or firewalld installed and stopped.
            (_, ["firewall-cmd", "--state"]) if self.tool == "stopped" => {
                ran(false, "not running\n")
            }
            _ => None,
        }
    }
}

/// The node ports of a state are its layer-4 routes' ports, with their transports; `15432/tcp`
/// reads back as it is written.
#[test]
fn a_states_node_ports_are_its_layer4_routes() {
    let state = EdgeState {
        l4_routes: vec![
            route("res_db/sql", tcp(15432)),
            route("res_s/stats", udp(10000)),
        ],
        ..EdgeState::default()
    };
    assert_eq!(node_ports(&state), BTreeSet::from([tcp(15432), udp(10000)]));
    assert_eq!(tcp(15432).to_string(), "15432/tcp");
    assert_eq!("10000/udp".parse::<Port>(), Ok(udp(10000)));
    assert!("10000/sctp".parse::<Port>().is_err());
    assert!("10000".parse::<Port>().is_err());
    assert!("x/tcp".parse::<Port>().is_err());
}

/// With `ufw`: a rule added says so, one the host has is already open, and closing a rule that
/// is gone is no error.
#[tokio::test]
async fn ufw_adds_and_deletes_the_ports_rule() {
    let host = Arc::new(Host::new("ufw", &["22/tcp"]));
    let fw = HostFirewall::new(host.clone());
    assert_eq!(fw.open(tcp(15432)).await, Ok(Opened::Added));
    assert_eq!(fw.open(tcp(22)).await, Ok(Opened::AlreadyOpen));
    assert_eq!(
        host.rules(),
        BTreeSet::from(["15432/tcp".into(), "22/tcp".into()])
    );
    fw.close(tcp(15432)).await.unwrap();
    fw.close(tcp(15432)).await.unwrap();
    assert_eq!(host.rules(), BTreeSet::from(["22/tcp".into()]));
    assert!(
        host.ran().iter().all(|c| !c.starts_with("firewall-cmd")),
        "ufw comes first, as in the H04 baseline"
    );
}

/// With `firewalld` running: a port is added for now and across reloads, unless the zone lets
/// it in already; closing removes both.
#[tokio::test]
async fn firewalld_adds_the_port_now_and_across_reloads() {
    let host = Arc::new(Host::new("firewalld", &["10000/udp"]));
    let fw = HostFirewall::new(host.clone());
    assert_eq!(fw.open(udp(10000)).await, Ok(Opened::AlreadyOpen));
    host.ran();
    assert_eq!(fw.open(tcp(15432)).await, Ok(Opened::Added));
    assert_eq!(
        host.ran(),
        [
            "ufw version",
            "firewall-cmd --state",
            "firewall-cmd --query-port=15432/tcp",
            "firewall-cmd --permanent --add-port=15432/tcp",
            "firewall-cmd --add-port=15432/tcp",
        ]
    );
    fw.close(tcp(15432)).await.unwrap();
    assert_eq!(host.rules(), BTreeSet::from(["10000/udp".into()]));
    assert_eq!(
        host.ran()[2..],
        [
            "firewall-cmd --permanent --remove-port=15432/tcp",
            "firewall-cmd --remove-port=15432/tcp",
        ]
    );
}

/// A host with neither, or with firewalld stopped, has nothing to open and nothing is changed.
#[tokio::test]
async fn a_host_without_a_firewall_has_nothing_to_open() {
    for tool in ["none", "stopped"] {
        let host = Arc::new(Host::new(tool, &[]));
        let fw = HostFirewall::new(host.clone());
        assert_eq!(fw.open(tcp(15432)).await, Ok(Opened::NoFirewall), "{tool}");
        fw.close(tcp(15432)).await.unwrap();
        assert_eq!(
            host.ran(),
            [
                "ufw version",
                "firewall-cmd --state",
                "ufw version",
                "firewall-cmd --state"
            ],
            "{tool}"
        );
    }
}

/// The agent opens the ports a state holds and closes only those it opened once they are gone:
/// a port the host let in already stays, then and after. What it opened is kept on disk and in
/// the artefact ledger, which forgets a port once closed.
#[tokio::test]
async fn the_agent_closes_only_the_ports_it_opened() {
    let dir = temp_dir("edge-ports");
    let host = Arc::new(Host::new("ufw", &["5432/tcp"]));
    let ledger = Arc::new(Ledger::at(Some(&dir), &dir));
    let ports = Ports::new(
        Arc::new(HostFirewall::new(host.clone())),
        Some(&dir),
        Some(ledger.clone()),
    );
    let ledger_ports = |ledger: &Ledger| -> Vec<String> {
        ledger
            .all()
            .into_iter()
            .filter(|a| a.kind == Kind::Port)
            .map(|a| a.name)
            .collect()
    };
    ports
        .sync(&BTreeSet::from([tcp(15432), tcp(5432), udp(10000)]))
        .await
        .unwrap();
    assert_eq!(
        ports.opened().await,
        BTreeSet::from([tcp(15432), udp(10000)])
    );
    assert_eq!(ledger_ports(&ledger), ["10000/udp", "15432/tcp"]);
    // Kept across a restart.
    let again = Ports::new(
        Arc::new(HostFirewall::new(host.clone())),
        Some(&dir),
        Some(ledger.clone()),
    );
    assert_eq!(
        again.opened().await,
        BTreeSet::from([tcp(15432), udp(10000)])
    );
    // A rule removed by hand comes back with the next state.
    host.rules
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .remove("15432/tcp");
    again
        .sync(&BTreeSet::from([tcp(15432), tcp(5432), udp(10000)]))
        .await
        .unwrap();
    assert!(host.rules().contains("15432/tcp"));
    // The routes go: the agent's ports close, the host's own stays.
    again.sync(&BTreeSet::new()).await.unwrap();
    assert_eq!(host.rules(), BTreeSet::from(["5432/tcp".into()]));
    assert!(again.opened().await.is_empty());
    assert_eq!(ledger_ports(&ledger), [] as [String; 0]);
    // Nothing wanted and nothing opened: no command at all.
    host.ran();
    again.sync(&BTreeSet::new()).await.unwrap();
    assert_eq!(host.ran(), [] as [String; 0]);
    let _ = std::fs::remove_dir_all(&dir);
}

/// A port the firewall refuses is named; the other ports are done all the same.
#[tokio::test]
async fn a_refused_port_is_named_and_the_others_are_done() {
    let host = Arc::new(Host::new("ufw", &["9999/tcp"]));
    host.refuse.store(true, Ordering::SeqCst);
    let ports = Ports::new(Arc::new(HostFirewall::new(host.clone())), None, None);
    let e = ports.sync(&BTreeSet::from([tcp(15432)])).await.unwrap_err();
    assert!(
        e.contains("opening 15432/tcp") && e.contains("could not add"),
        "{e}"
    );
    assert!(ports.opened().await.is_empty());
}

/// Ready addresses: every process answers on 10.0.0.5.
struct Ready;

#[async_trait]
impl Resolve for Ready {
    async fn addresses(&self, _key: &str, port: u16) -> Vec<String> {
        vec![format!("10.0.0.5:{port}")]
    }
}

fn route(id: &str, port: Port) -> L4Route {
    L4Route {
        id: id.into(),
        node_port: port.port,
        protocol: port.protocol,
        tls: L4Tls::None,
        hosts: Vec::new(),
        ip_allow: Vec::new(),
        proxy_protocol: ProxyProtocol::None,
        upstreams: vec![Upstream {
            process: id.into(),
            port: 5432,
            address: None,
        }],
        health: None,
    }
}

fn scoped(generation: u64, routes: Vec<L4Route>) -> EdgeState {
    EdgeState {
        generation,
        l4_routes: routes,
        ..EdgeState::default()
    }
}

/// Decision 16: the node ports of every scope's layer-4 routes are let in once the proxy serves
/// them, and a scope's port closes when its route goes. A refusal fails the apply, so One sends the
/// state again, and the same state then goes through.
#[tokio::test]
async fn the_edge_lets_in_the_node_ports_its_routes_listen_on() {
    let host = Arc::new(Host::new("ufw", &[]));
    let fake = FakeEdge::new();
    let ports = Arc::new(Ports::new(
        Arc::new(HostFirewall::new(host.clone())),
        None,
        None,
    ));
    let edge = Edge::new(Arc::new(fake.clone()), Arc::new(Ready), None).with_ports(ports.clone());
    edge.apply_scoped(
        Some("env/db"),
        &scoped(1, vec![route("res_db/sql", tcp(15432))]),
    )
    .await
    .unwrap();
    edge.apply_scoped(
        Some("env/s"),
        &scoped(1, vec![route("res_s/stats", udp(10000))]),
    )
    .await
    .unwrap();
    assert_eq!(
        host.rules(),
        BTreeSet::from(["15432/tcp".into(), "10000/udp".into()])
    );
    edge.apply_scoped(Some("env/db"), &scoped(2, Vec::new()))
        .await
        .unwrap();
    assert_eq!(host.rules(), BTreeSet::from(["10000/udp".into()]));
    assert_eq!(fake.state().l4_routes.len(), 1);

    let refusing = Arc::new(Host::new("ufw", &[]));
    refusing.refuse.store(true, Ordering::SeqCst);
    let edge = Edge::new(Arc::new(FakeEdge::new()), Arc::new(Ready), None).with_ports(Arc::new(
        Ports::new(Arc::new(HostFirewall::new(refusing.clone())), None, None),
    ));
    let state = scoped(1, vec![route("res_db/sql", tcp(15432))]);
    let e = edge.apply_scoped(Some("env/db"), &state).await.unwrap_err();
    assert!(e.to_string().contains("the host firewall"), "{e}");
    refusing.refuse.store(false, Ordering::SeqCst);
    edge.apply_scoped(Some("env/db"), &state).await.unwrap();
    assert_eq!(refusing.rules(), BTreeSet::from(["15432/tcp".into()]));
}
