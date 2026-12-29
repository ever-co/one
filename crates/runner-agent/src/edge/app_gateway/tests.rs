//! The gateway's accounts, folders and switch on the fake engine; a test stands in for each
//! generation's program by listening on its socket.

use std::collections::BTreeMap;
use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use async_trait::async_trait;

use super::{
    AppGateway, Config, EDGE_GROUP, Front, GATEWAY_USER, GENERATION, Identity, KIND, accounts,
    folder,
};
use crate::edge::container::{self, LABEL};
use crate::engine::{Engine as _, FakeEngine};

const IMAGE: &str = "ghcr.io/ever-co/ever-app-gateway@sha256:0000";

/// The ids the test gives the gateway's user and the edge's group: its own when it is not root (it
/// can give a folder no others), any when it is.
fn ids() -> (u32, u32) {
    let (uid, gid) = (
        nix::unistd::geteuid().as_raw(),
        nix::unistd::getegid().as_raw(),
    );
    if uid == 0 { (4242, 4243) } else { (uid, gid) }
}

fn etc(dir: &Path, group_members: &str, more_users: &str) -> PathBuf {
    let (uid, gid) = ids();
    let etc = dir.join("etc");
    std::fs::create_dir_all(&etc).unwrap();
    std::fs::write(
        etc.join("group"),
        format!("root:x:0:\nadm:x:4:syslog\n{EDGE_GROUP}:x:{gid}:{group_members}\n"),
    )
    .unwrap();
    std::fs::write(
        etc.join("passwd"),
        format!(
            "root:x:0:0:root:/root:/bin/bash\n{GATEWAY_USER}:x:{uid}:{gid}::/nonexistent:/usr/sbin/nologin\n{more_users}"
        ),
    )
    .unwrap();
    etc
}

fn scratch() -> PathBuf {
    let dir = std::env::temp_dir().join(format!("app-gateway-{}", ulid::Ulid::new()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn the_group_holds_the_gateway_alone() {
    let dir = scratch();
    let (uid, gid) = ids();
    let found = accounts(&etc(&dir, "", "")).unwrap();
    assert_eq!((found.gateway_uid, found.edge_gid), (uid, gid));
    // The gateway's user in the group's list too: still the gateway alone.
    accounts(&etc(&dir, GATEWAY_USER, "")).unwrap();
    let trent = format!("trent:x:5001:{gid}::/home/trent:/bin/sh\n");
    let eve = format!("eve:x:{uid}:100::/home/eve:/bin/sh\n");
    let twice = format!("{GATEWAY_USER}:x:5002:{gid}::/:/bin/false\n");
    for (members, users, says) in [
        ("ever-app-gateway,mallory", "", "mallory"),
        ("", trent.as_str(), "trent"),
        ("", eve.as_str(), "shares its id"),
        ("", twice.as_str(), "2 times"),
    ] {
        let refused = accounts(&etc(&dir, members, users)).unwrap_err();
        assert!(refused.contains(says), "{members} {users}: {refused}");
    }
    // Another group with the same id, the group twice, the gateway's user in another group.
    let etc_dir = etc(&dir, "", "");
    let groups = std::fs::read_to_string(etc_dir.join("group")).unwrap();
    for (more, says) in [
        (format!("wheel2:x:{gid}:\n"), "shares its id"),
        (format!("{EDGE_GROUP}:x:5003:\n"), "2 times"),
    ] {
        std::fs::write(etc_dir.join("group"), format!("{groups}{more}")).unwrap();
        let refused = accounts(&etc_dir).unwrap_err();
        assert!(refused.contains(says), "{more}: {refused}");
    }
    std::fs::write(
        etc_dir.join("passwd"),
        format!("{GATEWAY_USER}:x:{uid}:100::/:/bin/false\n"),
    )
    .unwrap();
    std::fs::write(etc_dir.join("group"), &groups).unwrap();
    let refused = accounts(&etc_dir).unwrap_err();
    assert!(refused.contains("primary group"), "{refused}");
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn a_folder_is_made_and_then_must_stay_as_made() {
    let dir = scratch();
    let (uid, gid) = ids();
    let made = dir.join("gateway");
    folder(&made, uid, gid, 0o750).unwrap();
    let meta = std::fs::metadata(&made).unwrap();
    assert_eq!(
        (meta.uid(), meta.gid(), meta.mode() & 0o7777),
        (uid, gid, 0o750)
    );
    folder(&made, uid, gid, 0o750).unwrap();
    std::fs::set_permissions(&made, std::fs::Permissions::from_mode(0o770)).unwrap();
    let refused = folder(&made, uid, gid, 0o750).unwrap_err();
    assert!(refused.contains("mode 770"), "{refused}");
    let link = dir.join("link");
    std::os::unix::fs::symlink(&made, &link).unwrap();
    assert!(
        folder(&link, uid, gid, 0o750)
            .unwrap_err()
            .contains("not a folder")
    );
    let file = dir.join("file");
    std::fs::write(&file, "").unwrap();
    assert!(
        folder(&file, uid, gid, 0o750)
            .unwrap_err()
            .contains("not a folder")
    );
    let _ = std::fs::remove_dir_all(dir);
}

/// What the edge was told, in order.
#[derive(Default)]
struct Told {
    sockets: Mutex<Vec<Option<String>>>,
}

#[async_trait]
impl Front for Told {
    async fn hand_to(&self, socket: Option<String>) -> Result<(), String> {
        self.sockets
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(socket);
        Ok(())
    }
}

impl Told {
    /// The socket the edge was told last (`"none"` when it was told none).
    fn last(&self) -> String {
        self.sockets
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .last()
            .expect("the edge was told")
            .clone()
            .unwrap_or_else(|| "none".into())
    }
}

/// The node's routes as a test sets them: the edge's state, the network of each process, and its
/// containers.
#[derive(Default)]
struct Routed {
    routes: Mutex<(ever_one_edge_api::EdgeState, BTreeMap<String, String>)>,
    containers: Mutex<BTreeMap<String, Vec<String>>>,
    /// The engine does not answer for the containers.
    broken: std::sync::atomic::AtomicBool,
}

impl Routed {
    fn set(&self, routes: ever_one_edge_api::EdgeState, networks: &[(&str, &str)]) {
        *self.routes.lock().unwrap_or_else(PoisonError::into_inner) = (
            routes,
            networks
                .iter()
                .map(|(p, n)| ((*p).to_owned(), (*n).to_owned()))
                .collect(),
        );
    }

    fn containers(&self, process: &str, names: &[&str]) {
        self.containers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(
                process.to_owned(),
                names.iter().map(|n| (*n).to_owned()).collect(),
            );
    }
}

#[async_trait]
impl super::apply::Routes for Routed {
    async fn ways(&self) -> crate::edge::Ways {
        crate::edge::Ways::of(&self.routes.lock().unwrap_or_else(PoisonError::into_inner).0)
    }

    async fn networks_of(&self, process: &str) -> Vec<String> {
        let routes = self.routes.lock().unwrap_or_else(PoisonError::into_inner);
        let mut networks: Vec<String> = routes.1.get(process).cloned().into_iter().collect();
        // A key without its environment names the process in each environment the test set.
        for (key, network) in &routes.1 {
            if key.split_once('/').is_some_and(|(_, rest)| rest == process) {
                networks.push(network.clone());
            }
        }
        networks.sort();
        networks.dedup();
        networks
    }

    async fn containers_of(&self, process: &str, _network: &str) -> Result<Vec<String>, String> {
        if self.broken.load(std::sync::atomic::Ordering::SeqCst) {
            return Err("the engine does not answer".into());
        }
        Ok(self
            .containers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(process)
            .cloned()
            .unwrap_or_default())
    }
}

struct Node {
    dir: PathBuf,
    engine: Arc<FakeEngine>,
    told: Arc<Told>,
    routes: Arc<Routed>,
    gateway: AppGateway,
    config: Config,
}

impl Node {
    /// A node whose edge runs with the edge's group (or without, when `grouped` is false).
    async fn new(members: &str, grouped: bool) -> Self {
        let dir = scratch();
        let (_, gid) = ids();
        let mut edge = container::Config::on_node(Some(&dir.join("state")));
        edge.run_dir = dir.join("run");
        std::fs::create_dir_all(&edge.run_dir).unwrap();
        std::fs::set_permissions(&edge.run_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        let edge = edge.with_edge_group(grouped.then_some(gid));
        let engine = Arc::new(FakeEngine::new());
        engine.pull(&edge.image).await.unwrap();
        let id = engine.create(&edge.spec()).await.unwrap();
        engine.start(&id).await.unwrap();
        let mut config = Config::on_node(
            &edge,
            Some(&dir.join("state")),
            IMAGE.into(),
            Identity {
                gateway: "gtw_1".into(),
                workspace: "wks_1".into(),
                home: "apps.example.com".into(),
            },
        );
        config.etc = etc(&dir, members, "");
        let told = Arc::new(Told::default());
        let gateway = Self::gateway(&engine, &told, &config);
        Self {
            dir,
            engine,
            told,
            routes: Arc::new(Routed::default()),
            gateway,
            config,
        }
    }

    fn gateway(engine: &Arc<FakeEngine>, told: &Arc<Told>, config: &Config) -> AppGateway {
        AppGateway::new(engine.clone(), told.clone(), config.clone()).timing(
            Duration::from_millis(500),
            Duration::ZERO,
            Duration::from_secs(1),
        )
    }

    /// Listens as generation `n`'s program once its container is made, until the test ends.
    fn program(&self, n: u64) -> tokio::task::JoinHandle<()> {
        let engine = self.engine.clone();
        let path = self
            .config
            .layout
            .gateway_folder()
            .join(format!("apps-{n}.sock"));
        tokio::spawn(async move {
            while engine.spec(&format!("ever-app-gateway-{n}")).is_none() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            let listener = tokio::net::UnixListener::bind(&path).unwrap();
            loop {
                let _ = listener.accept().await;
            }
        })
    }

    async fn running(&self) -> Vec<String> {
        let mut names: Vec<String> = self
            .engine
            .containers()
            .await
            .unwrap()
            .into_iter()
            .filter(|c| c.labels.get(LABEL).map(String::as_str) == Some(KIND))
            .filter(|c| c.state == "running")
            .map(|c| c.name)
            .collect();
        names.sort();
        names
    }
}

impl Drop for Node {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// Decision 11: the next generation starts with its own socket; once it listens the edge sends it
/// the requests, and the one before drains and goes with its socket. The container is the
/// gateway's user with the edge's group, on its own internal network, read-only, its two
/// folders and its state.
#[tokio::test]
async fn a_switch_hands_the_requests_to_the_next_and_the_one_before_goes() {
    let node = Node::new("", true).await;
    let (uid, gid) = ids();
    let one = node.program(1);
    assert_eq!(node.gateway.switch().await.unwrap(), 1);
    assert_eq!(node.told.last(), "/run/ever-edge/gateway/apps-1.sock");
    let spec = node.engine.spec("ever-app-gateway-1").unwrap();
    assert_eq!(spec.user, Some(format!("{uid}:{gid}")));
    assert_eq!(spec.labels.get(LABEL).map(String::as_str), Some(KIND));
    assert_eq!(spec.labels.get(GENERATION).map(String::as_str), Some("1"));
    assert!(!spec.labels.contains_key("ever.managed"));
    assert_eq!(spec.network, "ever-app-gateway");
    let own = node.engine.networks().await.unwrap();
    let own = own.iter().find(|n| n.name == "ever-app-gateway").unwrap();
    assert!(own.internal, "{own:?}");
    assert_eq!(own.labels.get(LABEL).map(String::as_str), Some(KIND));
    assert!(!own.labels.contains_key("ever.managed"));
    assert_eq!(spec.runtime.read_only_root, Some(true));
    assert!(spec.runtime.cap_add.is_empty());
    // It routes nothing between the environments' networks.
    assert_eq!(
        spec.runtime
            .sysctls
            .get("net.ipv4.ip_forward")
            .map(String::as_str),
        Some("0")
    );
    let args = spec.args.join(" ");
    for part in [
        "--reach node",
        "--front socket:/run/ever-edge/gateway/apps-1.sock",
        "--inner /run/ever-edge/inner/inner.sock",
        "--store file:/var/lib/ever-app-gateway/store/gateway.db",
        "--copies /var/lib/ever-app-gateway/copies",
        "--keys /var/lib/ever-app-gateway/config/keys",
    ] {
        assert!(args.contains(part), "{part}: {args}");
    }
    let mounts: Vec<(&str, &str, bool)> = spec
        .mounts
        .iter()
        .map(|m| (m.source.as_str(), m.target.as_str(), m.read_only))
        .collect();
    let gateway_folder = node.config.layout.gateway_folder().display().to_string();
    let inner_folder = node.config.layout.inner_folder().display().to_string();
    let state = node.config.state_dir.display().to_string();
    assert_eq!(
        mounts,
        vec![
            (gateway_folder.as_str(), "/run/ever-edge/gateway", false),
            (inner_folder.as_str(), "/run/ever-edge/inner", true),
            (state.as_str(), "/var/lib/ever-app-gateway", false),
        ]
    );
    let mode = |p: PathBuf| {
        let m = std::fs::metadata(p).unwrap();
        (m.gid(), m.mode() & 0o7777)
    };
    assert_eq!(mode(node.config.layout.gateway_folder()), (gid, 0o750));
    assert_eq!(mode(node.config.layout.inner_folder()), (gid, 0o2750));
    assert_eq!(mode(node.config.state_dir.join("store")), (gid, 0o700));

    let two = node.program(2);
    assert_eq!(node.gateway.switch().await.unwrap(), 2);
    assert_eq!(node.told.last(), "/run/ever-edge/gateway/apps-2.sock");
    node.gateway.settled().await;
    assert_eq!(node.running().await, vec!["ever-app-gateway-2"]);
    assert!(node.engine.spec("ever-app-gateway-1").is_none(), "removed");
    let gone = node.config.layout.gateway_folder().join("apps-1.sock");
    assert!(!gone.exists(), "its socket went with it");
    one.abort();
    two.abort();
}

/// A new gateway that does not listen in time is removed; the one before keeps the requests.
#[tokio::test]
async fn a_gateway_that_does_not_listen_goes_and_the_one_before_serves() {
    let node = Node::new("", true).await;
    let one = node.program(1);
    node.gateway.switch().await.unwrap();
    let refused = node.gateway.switch().await.unwrap_err();
    assert!(refused.contains("did not listen"), "{refused}");
    assert_eq!(node.told.last(), "/run/ever-edge/gateway/apps-1.sock");
    assert_eq!(node.running().await, vec!["ever-app-gateway-1"]);
    assert!(node.engine.spec("ever-app-gateway-2").is_none());
    one.abort();
}

/// Socket group membership: another member, or an edge without the group, and no
/// gateway starts.
#[tokio::test]
async fn no_gateway_starts_unless_the_group_is_the_edges_alone() {
    let crowded = Node::new("ever-app-gateway,mallory", true).await;
    let refused = crowded.gateway.switch().await.unwrap_err();
    assert!(refused.contains("mallory"), "{refused}");
    assert!(crowded.running().await.is_empty());
    assert!(
        !crowded.config.layout.gateway_folder().exists(),
        "no folder made"
    );

    let ungrouped = Node::new("", false).await;
    let refused = ungrouped.gateway.switch().await.unwrap_err();
    assert!(refused.contains("without the group"), "{refused}");
    assert!(ungrouped.running().await.is_empty());

    let loose = Node::new("", true).await;
    let (uid, gid) = ids();
    folder(&loose.config.layout.gateway_folder(), uid, gid, 0o750).unwrap();
    std::fs::set_permissions(
        loose.config.layout.gateway_folder(),
        std::fs::Permissions::from_mode(0o777),
    )
    .unwrap();
    let refused = loose.gateway.switch().await.unwrap_err();
    assert!(refused.contains("mode 777"), "{refused}");
    assert!(loose.running().await.is_empty());
}

/// After the agent starts again: the newest gateway that listens gets the requests, the others go.
#[tokio::test]
async fn after_a_restart_the_newest_that_listens_serves() {
    let node = Node::new("", true).await;
    let one = node.program(1);
    let two = node.program(2);
    node.gateway.switch().await.unwrap();
    node.gateway.switch().await.unwrap();
    node.gateway.settled().await;
    // A third that was made and never listened (the agent stopped in the middle of a switch).
    let accounts = accounts(&node.config.etc).unwrap();
    let id = node
        .engine
        .create(&node.config.spec(3, accounts))
        .await
        .unwrap();
    node.engine.start(&id).await.unwrap();

    let again = Node::gateway(&node.engine, &node.told, &node.config);
    assert_eq!(again.resume().await.unwrap(), Some(2));
    assert_eq!(node.told.last(), "/run/ever-edge/gateway/apps-2.sock");
    again.settled().await;
    assert_eq!(node.running().await, vec!["ever-app-gateway-2"]);
    // One that the engine restarted and that does not listen yet keeps them: it listens soon.
    two.abort();
    tokio::time::sleep(Duration::from_millis(50)).await;
    let restarted = Node::gateway(&node.engine, &node.told, &node.config);
    assert_eq!(restarted.resume().await.unwrap(), Some(2));
    assert_eq!(node.running().await, vec!["ever-app-gateway-2"]);
    one.abort();
}

/// What One asks for: the gateway `gtw_1` with the image whose digest is `hex` 64 times.
fn wanted(hex: char) -> ever_one_node_proto::gateway::GatewayApply {
    let digest = std::iter::repeat_n(hex, 64).collect::<String>();
    serde_json::from_value(serde_json::json!({
        "digest": format!("ghcr.io/ever-co/ever-app-gateway@sha256:{digest}"),
        "config": {
            "gateway": "gtw_1",
            "workspace": "wks_1",
            "home": "apps.example.com",
            "pin": { "key": { "kty": "EC", "crv": "P-256", "x": "eA", "y": "eQ" }, "owner": "cp_1" },
        },
    }))
    .unwrap()
}

impl Node {
    /// What answers `app_gateway.apply` on this node; One is at `https://one.example.com`.
    fn applier(&self) -> super::apply::GatewayNode {
        super::apply::GatewayNode::new(
            self.engine.clone(),
            self.told.clone(),
            self.routes.clone(),
            self.config.clone(),
            "https://one.example.com/",
            tokio_util::sync::CancellationToken::new(),
        )
        .unwrap()
        .timing(
            Duration::from_millis(500),
            Duration::ZERO,
            Duration::from_secs(1),
        )
    }

    fn mode_of(&self, name: &str) -> (u32, u32, u32) {
        let meta = std::fs::metadata(self.config.state_dir.join(name)).unwrap();
        (meta.uid(), meta.gid(), meta.mode() & 0o7777)
    }
}

/// `app_gateway.apply`: the image One names runs with the link through the agent's socket. Before
/// it starts, the pin is kept (public, 0444), a sealing key is made on the node (the gateway's user's,
/// 0400) and what One asked for is kept for a restart (the agent's, 0600), with nothing of the key.
#[tokio::test]
async fn an_apply_runs_the_image_with_its_link_and_keeps_its_key_on_the_node() {
    let node = Node::new("", true).await;
    let (uid, gid) = ids();
    let agent = (
        nix::unistd::geteuid().as_raw(),
        nix::unistd::getegid().as_raw(),
    );
    let one = node.program(1);
    let applier = node.applier();
    let first = wanted('a');
    let answer = applier.apply(&first).await.unwrap();
    assert_eq!(answer.generation, 1);
    assert_eq!(answer.serving, first.digest);
    assert_eq!(node.told.last(), "/run/ever-edge/gateway/apps-1.sock");
    let spec = node.engine.spec("ever-app-gateway-1").unwrap();
    assert_eq!(spec.image, first.digest);
    let args = spec.args.join(" ");
    for part in [
        "--gateway gtw_1 --workspace wks_1 --home apps.example.com",
        "--link socket:/var/lib/ever-app-gateway/link/one.sock",
        "--link-audience https://one.example.com --digest sha256:aaaa",
    ] {
        assert!(args.contains(part), "{part}: {args}");
    }

    assert_eq!(node.mode_of("config/pin.json"), (agent.0, agent.1, 0o444));
    let pin: serde_json::Value = serde_json::from_slice(
        &std::fs::read(node.config.state_dir.join("config/pin.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(pin["owner"], "cp_1");
    assert_eq!(node.mode_of("config/keys"), (uid, gid, 0o400));
    let keys = std::fs::read_to_string(node.config.state_dir.join("config/keys")).unwrap();
    let (name, secret) = keys.trim().split_once(' ').unwrap();
    assert_eq!(name, "node-1");
    assert_eq!(secret.len(), 43, "32 bytes in base64url");
    assert_eq!(
        node.mode_of("config/wanted.json"),
        (agent.0, agent.1, 0o600)
    );
    let kept = std::fs::read_to_string(node.config.state_dir.join("config/wanted.json")).unwrap();
    assert!(!kept.contains(secret), "the key stays out of {kept}");
    assert_eq!(
        serde_json::from_str::<ever_one_node_proto::gateway::GatewayApply>(&kept).unwrap(),
        first
    );
    // The link: a folder of the agent's that the gateway's user may pass, a socket of that user's.
    assert_eq!(node.mode_of("link"), (agent.0, gid, 0o750));
    assert_eq!(node.mode_of("link/one.sock").2, 0o600);
    assert_eq!(node.mode_of("link/one.sock").0, uid);
    assert!(
        !node.config.state_dir.join("link/one.next").exists(),
        "bound under another name, then renamed"
    );

    // The same again changes nothing; another image is the next generation.
    assert_eq!(applier.apply(&first).await.unwrap().generation, 1);
    assert!(node.engine.spec("ever-app-gateway-2").is_none());
    let two = node.program(2);
    let next = wanted('b');
    assert_eq!(applier.apply(&next).await.unwrap().generation, 2);
    assert_eq!(node.told.last(), "/run/ever-edge/gateway/apps-2.sock");
    // The key made at the first apply stays.
    let after = std::fs::read_to_string(node.config.state_dir.join("config/keys")).unwrap();
    assert_eq!(after, keys);
    // A keys file left wider is narrowed again, and its key kept.
    let path = node.config.state_dir.join("config/keys");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
    assert_eq!(applier.apply(&next).await.unwrap().generation, 2);
    assert_eq!(node.mode_of("config/keys"), (uid, gid, 0o400));
    assert_eq!(std::fs::read_to_string(&path).unwrap(), keys);
    // What One asked for, when it cannot be read, counts as nothing
    // asked; it is set aside and the next apply runs.
    let wanted_path = node.config.state_dir.join("config/wanted.json");
    std::fs::write(&wanted_path, b"{ not json").unwrap();
    // A generation served before the file was lost: the pin stays fixed.
    let mut other_pin = next.clone();
    other_pin.config.pin.owner = "cp_2".into();
    let refused = applier.apply(&other_pin).await.unwrap_err();
    assert_eq!(refused.code, "conflict", "{refused:?}");
    let three = node.program(3);
    assert_eq!(applier.apply(&next).await.unwrap().generation, 3);
    assert!(node.config.state_dir.join("config/wanted.unread").exists());
    let kept = std::fs::read_to_string(&wanted_path).unwrap();
    assert_eq!(
        serde_json::from_str::<ever_one_node_proto::gateway::GatewayApply>(&kept).unwrap(),
        next
    );
    one.abort();
    two.abort();
    three.abort();
}

/// Another pin, another gateway or a payload that is not one is refused before anything starts.
#[tokio::test]
async fn an_apply_keeps_its_pin_and_its_gateway() {
    use crate::link::CommandHandler as _;
    let node = Node::new("", true).await;
    let one = node.program(1);
    let applier = node.applier();
    applier.apply(&wanted('a')).await.unwrap();
    let mut other_pin = wanted('b');
    other_pin.config.pin.owner = "cp_2".into();
    let refused = applier.apply(&other_pin).await.unwrap_err();
    assert_eq!(refused.code, "conflict", "{refused:?}");
    let mut other_gateway = wanted('b');
    other_gateway.config.gateway = "gtw_2".into();
    let refused = applier.apply(&other_gateway).await.unwrap_err();
    assert_eq!(refused.code, "conflict", "{refused:?}");
    let mut tagged = wanted('b');
    tagged.digest = "ghcr.io/ever-co/ever-app-gateway:latest".into();
    let refused = applier.apply(&tagged).await.unwrap_err();
    assert_eq!(refused.code, "invalid", "{refused:?}");
    assert!(node.engine.spec("ever-app-gateway-2").is_none());

    // Over the link: the command's answer.
    let command = ever_one_node_proto::command::Command {
        id: "cmd_1".into(),
        key: "k1".into(),
        name: "app_gateway.apply".into(),
        payload: serde_json::to_value(wanted('a')).unwrap(),
        expires_at_ms: None,
        principal: None,
        plan: None,
        sig: None,
    };
    let handler = super::apply::GatewayApplyCommand(Arc::new(node.applier()));
    match handler.handle(&command).await {
        ever_one_node_proto::command::Outcome::Ok { value } => assert_eq!(value["generation"], 1),
        other => panic!("{other:?}"),
    }
    let bare = ever_one_node_proto::command::Command {
        payload: serde_json::json!({ "digest": 1 }),
        ..command
    };
    match handler.handle(&bare).await {
        ever_one_node_proto::command::Outcome::Error { code, .. } => {
            assert_eq!(code.as_str(), "invalid");
        }
        other => panic!("{other:?}"),
    }
    one.abort();
}

/// After the agent starts again, the gateway One asked for last serves again: the one that listens,
/// with no new generation.
#[tokio::test]
async fn after_a_restart_the_gateway_one_asked_for_serves_again() {
    let node = Node::new("", true).await;
    let one = node.program(1);
    assert_eq!(
        node.applier().resume().await.unwrap(),
        None,
        "One never asked"
    );
    node.applier().apply(&wanted('a')).await.unwrap();
    let again = node.applier();
    assert_eq!(again.resume().await.unwrap(), Some(1));
    assert!(node.engine.spec("ever-app-gateway-2").is_none());
    assert_eq!(node.told.last(), "/run/ever-edge/gateway/apps-1.sock");
    one.abort();
}

/// Before a generation has served, another pin replaces the kept one: a first apply that never
/// served (its image did not come) cannot fix a wrong pin for good. Once one has, it is fixed.
#[tokio::test]
async fn a_pin_is_fixed_once_a_generation_has_served() {
    let node = Node::new("", true).await;
    let applier = node.applier();
    let first = wanted('a');
    node.engine.refuse_pull(&first.digest);
    let refused = applier.apply(&first).await.unwrap_err();
    assert_eq!(refused.code, "failed", "{refused:?}");
    assert!(!node.config.state_dir.join("config/wanted.json").exists());
    let pin = || {
        let text = std::fs::read(node.config.state_dir.join("config/pin.json")).unwrap();
        serde_json::from_slice::<serde_json::Value>(&text).unwrap()["owner"].clone()
    };
    assert_eq!(pin(), "cp_1", "kept, not fixed");

    let one = node.program(1);
    let mut right = wanted('b');
    right.config.pin.owner = "cp_2".into();
    assert_eq!(applier.apply(&right).await.unwrap().generation, 1);
    assert_eq!(pin(), "cp_2", "the other pin took its place");
    assert_eq!(node.mode_of("config/pin.json").2, 0o444);

    let mut later = wanted('b');
    later.config.pin.owner = "cp_3".into();
    let refused = applier.apply(&later).await.unwrap_err();
    assert_eq!(refused.code, "conflict", "{refused:?}");
    assert_eq!(pin(), "cp_2", "fixed once a generation served");
    one.abort();
}

impl Node {
    /// The edge's container.
    async fn edge_id(&self) -> String {
        let containers = self.engine.containers().await.unwrap();
        let edge = containers.iter().find(|c| c.name == self.config.edge);
        edge.expect("the edge").id.clone()
    }

    /// A resume of the gateway One asked for as a task, its first wait `first` (doubling to four
    /// times that).
    fn resuming(
        &self,
        first: Duration,
    ) -> (
        Arc<super::apply::GatewayNode>,
        tokio::task::JoinHandle<Option<u64>>,
    ) {
        let again = Arc::new(self.applier().resume_waits(first, first * 4));
        let resuming = again.clone();
        let task = tokio::spawn(async move {
            resuming
                .resume_until_served(&tokio_util::sync::CancellationToken::new())
                .await
        });
        (again, task)
    }
}

/// After a restart whose edge comes up late, the agent keeps trying (the waits doubling) until the
/// gateway serves; it does not wait for One.
#[tokio::test]
async fn the_resume_keeps_trying_until_the_edge_runs() {
    let node = Node::new("", true).await;
    let one = node.program(1);
    node.applier().apply(&wanted('a')).await.unwrap();
    let edge = node.edge_id().await;
    node.engine.stop(&edge, 0).await.unwrap();

    let (_, task) = node.resuming(Duration::from_millis(20));
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert!(!task.is_finished(), "it tries while the edge is down");
    node.engine.start(&edge).await.unwrap();
    let resumed = tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("it serves once the edge runs")
        .unwrap();
    assert_eq!(resumed, Some(1));
    assert!(node.engine.spec("ever-app-gateway-2").is_none());
    one.abort();
}

/// An apply of One's that fails (the edge is still down) does not end the tries: `wanted.json` is as
/// it was, and the resume brings back what served last once it can.
#[tokio::test]
async fn an_apply_that_fails_does_not_end_the_resume() {
    let node = Node::new("", true).await;
    let one = node.program(1);
    node.applier().apply(&wanted('a')).await.unwrap();
    let edge = node.edge_id().await;
    node.engine.stop(&edge, 0).await.unwrap();

    let (again, task) = node.resuming(Duration::from_millis(20));
    let refused = again.apply(&wanted('b')).await.unwrap_err();
    assert_eq!(refused.code, "failed", "the edge is down: {refused:?}");
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!task.is_finished(), "it still tries");
    node.engine.start(&edge).await.unwrap();
    let resumed = tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("it serves once the edge runs")
        .unwrap();
    assert_eq!(resumed, Some(1), "what served last");
    one.abort();
}

/// An apply of One's that serves ends the tries at once (it wakes the resume from its wait), and
/// the resume does not run after it.
#[tokio::test]
async fn an_apply_that_serves_ends_the_resume() {
    let node = Node::new("", true).await;
    let one = node.program(1);
    node.applier().apply(&wanted('a')).await.unwrap();
    let edge = node.edge_id().await;
    node.engine.stop(&edge, 0).await.unwrap();

    // One try with the edge down, then a wait far longer than the test. The apply comes after
    // that try, so that it is the wake that ends the wait.
    let (again, task) = node.resuming(Duration::from_secs(600));
    let begun = std::time::Instant::now();
    while again.resume_tries() == 0 {
        assert!(begun.elapsed() < Duration::from_secs(5), "a first try");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(!task.is_finished(), "the edge is down: it waits");
    node.engine.start(&edge).await.unwrap();
    assert_eq!(again.apply(&wanted('a')).await.unwrap().generation, 1);
    let resumed = tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("the tries end")
        .unwrap();
    assert_eq!(resumed, None, "the apply served, not the resume");
    one.abort();
}

/// An HTTP route `id` to `process`: the gateway decides it when `app`, otherwise it has no gate.
fn route(id: &str, process: &str, app: bool) -> ever_one_edge_api::HttpRoute {
    let host = format!("{id}.example.com");
    let mut route = ever_one_edge_api::HttpRoute::new(
        id,
        &[host.as_str()],
        vec![ever_one_edge_api::Upstream {
            process: process.into(),
            port: 8080,
            address: None,
        }],
    );
    if app {
        route.auth = ever_one_edge_api::Auth::App {
            app: "app_1".into(),
        };
    }
    route
}

/// A layer-4 route `id` to `process`.
fn l4(id: &str, process: &str) -> ever_one_edge_api::L4Route {
    ever_one_edge_api::L4Route {
        id: id.into(),
        node_port: 30_001,
        protocol: ever_one_edge_api::L4Protocol::Tcp,
        tls: ever_one_edge_api::L4Tls::default(),
        hosts: Vec::new(),
        ip_allow: Vec::new(),
        proxy_protocol: ever_one_edge_api::ProxyProtocol::default(),
        upstreams: vec![ever_one_edge_api::Upstream {
            process: process.into(),
            port: 5432,
            address: None,
        }],
        health: None,
    }
}

fn routes(
    http: Vec<ever_one_edge_api::HttpRoute>,
    l4: Vec<ever_one_edge_api::L4Route>,
) -> ever_one_edge_api::EdgeState {
    ever_one_edge_api::EdgeState {
        generation: 1,
        http_routes: http,
        l4_routes: l4,
        ..ever_one_edge_api::EdgeState::default()
    }
}

/// The processes of the tests below and their networks: two environments of one project, and one
/// of another.
const PROCESSES: [(&str, &str); 4] = [
    ("prod/res_a/web", "ever-prj_1-prod"),
    ("prod/res_b/db", "ever-prj_1-prod"),
    ("staging/res_a/web", "ever-prj_1-staging"),
    ("prod/res_c/web", "ever-prj_2-prod"),
];

impl Node {
    /// The environment networks of [`PROCESSES`], One's, and a network that is not.
    async fn environments(&self) {
        let ours = BTreeMap::from([(
            ever_one_node_proto::runtime::MANAGED.to_owned(),
            "true".to_owned(),
        )]);
        for name in ["ever-prj_1-prod", "ever-prj_1-staging", "ever-prj_2-prod"] {
            self.engine
                .create_network(name, &ours, false)
                .await
                .unwrap();
        }
        self.engine
            .create_network("the-persons-own", &BTreeMap::new(), false)
            .await
            .unwrap();
    }

    /// An app's container `name`, running on `network`.
    async fn app_on(&self, name: &str, network: &str) {
        let mut spec = self.engine.spec(&self.config.edge).unwrap();
        spec.name = name.into();
        spec.network = network.into();
        spec.labels = BTreeMap::from([(
            ever_one_node_proto::runtime::MANAGED.to_owned(),
            "true".to_owned(),
        )]);
        let id = self.engine.create(&spec).await.unwrap();
        self.engine.start(&id).await.unwrap();
    }

    /// The networks the container `name` is on, as the engine has them.
    async fn on(&self, name: &str) -> Vec<String> {
        let mut on = Vec::new();
        for network in self.engine.networks().await.unwrap() {
            let members = self.engine.members(&network.name).await.unwrap();
            if members.iter().any(|m| m.name == name) {
                on.push(network.name);
            }
        }
        on.sort();
        on
    }
}

/// The gateway's one listener on TCP is its services listener. The front and the link are
/// sockets, the inner listener a socket's path in the run directory.
#[test]
fn the_gateway_listens_on_tcp_only_for_its_services() {
    let dir = scratch();
    let mut edge = container::Config::on_node(Some(&dir.join("state")));
    edge.run_dir = dir.join("run");
    let mut config = Config::on_node(
        &edge,
        Some(&dir.join("state")),
        IMAGE.into(),
        Identity {
            gateway: "gtw_1".into(),
            workspace: "wks_1".into(),
            home: "apps.example.com".into(),
        },
    );
    config.link = Some(super::Linked {
        audience: "https://one.example.com".into(),
        digest: "sha256:aaaa".into(),
    });
    config.join = vec!["ever-prj_1-prod".into()];
    let (uid, gid) = ids();
    let spec = config.spec(
        1,
        super::Accounts {
            gateway_uid: uid,
            edge_gid: gid,
        },
    );
    let value = |flag: &str| {
        let at = spec.args.iter().position(|a| a == flag).unwrap();
        spec.args[at + 1].clone()
    };
    assert!(value("--front").starts_with("socket:/run/"), "{spec:?}");
    assert!(value("--link").starts_with("socket:/var/lib/"), "{spec:?}");
    assert!(value("--inner").starts_with("/run/"), "{spec:?}");
    let tcp: Vec<&String> = spec
        .args
        .iter()
        .filter(|a| a.parse::<std::net::SocketAddr>().is_ok() || a.starts_with("tcp:"))
        .collect();
    assert_eq!(tcp, ["0.0.0.0:8787"], "{:?}", spec.args);
    assert_eq!(value("--services"), "0.0.0.0:8787");
    let _ = std::fs::remove_dir_all(&dir);
}

impl Node {
    /// The members of the network `name`, by name; none when the engine has no such network.
    async fn members_of(&self, name: &str) -> Option<Vec<String>> {
        let members = self.engine.members(name).await.ok()?;
        Some(members.into_iter().map(|m| m.name).collect())
    }

    /// The network `name` as the engine has it.
    async fn network(&self, name: &str) -> Option<crate::engine::Network> {
        let networks = self.engine.networks().await.unwrap();
        networks.into_iter().find(|n| n.name == name)
    }
}

/// A new generation is made on the gateway's own internal network, where it is alone, and
/// joins each environment's internal network before it starts, as `gateway.ever.internal`. There
/// it is with the containers of its apps alone; never on an environment's own network.
#[tokio::test]
async fn a_new_gateway_is_on_internal_networks_alone() {
    let node = Node::new("", true).await;
    node.environments().await;
    node.app_on("web-0", "ever-prj_1-prod").await;
    node.app_on("db-0", "ever-prj_1-prod").await;
    node.app_on("stage-0", "ever-prj_1-staging").await;
    node.routes.set(
        routes(
            vec![
                route("web", "prod/res_a/web", true),
                route("stage", "staging/res_a/web", true),
            ],
            Vec::new(),
        ),
        &PROCESSES,
    );
    node.routes.containers("prod/res_a/web", &["web-0"]);
    node.routes.containers("staging/res_a/web", &["stage-0"]);
    let one = node.program(1);
    let applied = node.applier().apply(&wanted('a')).await.unwrap();
    assert_eq!(applied.networks, ["ever-prj_1-prod", "ever-prj_1-staging"]);
    assert!(applied.private_network);
    let spec = node.engine.spec("ever-app-gateway-1").unwrap();
    assert_eq!(
        (spec.network.as_str(), spec.alias.as_str()),
        ("ever-app-gateway", "")
    );
    assert_eq!(
        node.on("ever-app-gateway-1").await,
        [
            "ever-app-gateway",
            "ever-gw-prj_1-prod",
            "ever-gw-prj_1-staging"
        ]
    );
    let own = node.members_of("ever-app-gateway").await.unwrap();
    assert_eq!(own, ["ever-app-gateway-1"], "alone on its own");
    for (environment, app) in [
        ("ever-prj_1-prod", "web-0"),
        ("ever-prj_1-staging", "stage-0"),
    ] {
        let name = super::internal_network(environment);
        let network = node.network(&name).await.unwrap();
        assert!(network.internal, "{network:?}");
        assert_eq!(network.labels.get(LABEL).map(String::as_str), Some(KIND));
        assert_eq!(
            network.labels.get(super::SERVES_LABEL).map(String::as_str),
            Some(environment)
        );
        assert!(!network.labels.contains_key("ever.managed"));
        let members = node.members_of(&name).await.unwrap();
        assert_eq!(
            members,
            ["ever-app-gateway-1", app],
            "the database stays out"
        );
        let joined = node.engine.joined(&name);
        let gateway = joined.iter().find(|(c, _)| c == "ever-app-gateway-1");
        assert_eq!(gateway.unwrap().1, ["gateway.ever.internal"]);
    }
    let calls = node.engine.take_calls();
    let at = |call: &str| calls.iter().position(|c| c == call).unwrap();
    assert!(
        at("connect ever-app-gateway-1 ever-gw-prj_1-prod") < at("start ever-app-gateway-1"),
        "{calls:?}"
    );
    one.abort();
}

/// A report of the environment name alone cannot stand in for the actual
/// service network. A lost join is observable and recoverable without a switch.
#[tokio::test]
async fn private_readback_checks_actual_membership_and_rejects_an_unrelated_peer() {
    let node = Node::new("", true).await;
    node.environments().await;
    let env = "ever-prj_1-prod";
    node.app_on("web-0", env).await;
    node.routes.set(
        routes(vec![route("web", "prod/res_a/web", true)], vec![]),
        &PROCESSES,
    );
    node.routes.containers("prod/res_a/web", &["web-0"]);
    let one = node.program(1);
    let applier = node.applier();
    applier.apply(&wanted('a')).await.unwrap();
    let mut status = applier.look().await.unwrap();
    assert!(applier.checked_network(env, &mut status).await.unwrap());
    node.engine
        .disconnect(&super::internal_network(env), "web-0")
        .await
        .unwrap();
    assert!(!applier.checked_network(env, &mut status).await.unwrap());
    applier.rejoin().await.unwrap();
    assert!(applier.checked_network(env, &mut status).await.unwrap());
    node.app_on("other-0", env).await;
    assert!(!applier.checked_network(env, &mut status).await.unwrap());
    assert!(!status.private_network);
    one.abort();
}

/// An upstream named without its environment (`res_a/web`), which both
/// environments run, opens no environment: none of their apps joins an internal network for it, so
/// staging's never reach prod's (decision 5). A route that names its environment still counts.
#[tokio::test]
async fn an_upstream_without_its_environment_run_by_two_joins_neither() {
    let node = Node::new("", true).await;
    node.environments().await;
    node.app_on("web-0", "ever-prj_1-prod").await;
    node.app_on("stage-0", "ever-prj_1-staging").await;
    node.app_on("other-0", "ever-prj_2-prod").await;
    node.routes.set(
        routes(
            vec![
                route("both", "res_a/web", true),
                route("other", "prod/res_c/web", true),
            ],
            Vec::new(),
        ),
        &PROCESSES,
    );
    node.routes.containers("res_a/web", &["web-0", "stage-0"]);
    node.routes.containers("prod/res_c/web", &["other-0"]);
    let one = node.program(1);
    let applied = node.applier().apply(&wanted('a')).await.unwrap();
    assert_eq!(applied.networks, ["ever-prj_2-prod"], "{applied:?}");
    assert_eq!(node.on("web-0").await, ["ever-prj_1-prod"]);
    assert_eq!(node.on("stage-0").await, ["ever-prj_1-staging"]);
    assert_eq!(
        node.on("other-0").await,
        ["ever-gw-prj_2-prod", "ever-prj_2-prod"]
    );
    for name in ["ever-gw-prj_1-prod", "ever-gw-prj_1-staging"] {
        assert!(node.network(name).await.is_none(), "{name}");
    }
    one.abort();
}

/// A first apply whose re-join of the apps fails after the switch still
/// says what serves. The node's state has the new generation at once, the apply answers with a
/// warning, and the next re-join puts the apps on their networks.
#[tokio::test]
async fn a_first_apply_whose_rejoin_fails_serves_and_the_next_rejoin_mends_it() {
    let node = Node::new("", true).await;
    node.environments().await;
    node.app_on("web-0", "ever-prj_1-prod").await;
    node.routes.set(
        routes(vec![route("web", "prod/res_a/web", true)], Vec::new()),
        &PROCESSES,
    );
    // The app's container is named, but the engine has none of that name: its connect fails, as
    // one that the workloads removed in between.
    node.routes.containers("prod/res_a/web", &["web-gone"]);
    let one = node.program(1);
    let applier = node.applier();
    let first = applier.apply(&wanted('a')).await.unwrap();
    assert_eq!(first.generation, 1);
    let warning = first.warning.clone().unwrap_or_default();
    assert!(warning.contains("web-gone"), "{first:?}");
    let looked = applier.look().await.unwrap();
    assert_eq!(
        looked.serving.map(|serving| serving.generation),
        Some(1),
        "what serves is known"
    );
    // The app is back as the workloads have it: the next re-join takes it in.
    node.routes.containers("prod/res_a/web", &["web-0"]);
    applier.rejoin().await.unwrap();
    assert_eq!(
        node.on("web-0").await,
        ["ever-gw-prj_1-prod", "ever-prj_1-prod"]
    );
    one.abort();
}

/// The internal networks follow the routes under the apply's lock: made when an app comes,
/// a new replica joined when an apply wakes the gateway, gone (after their members left) when the
/// app moves or its environment goes; the same generation serves throughout.
#[tokio::test]
async fn the_internal_networks_follow_the_routes() {
    let node = Node::new("", true).await;
    node.environments().await;
    node.app_on("web-0", "ever-prj_1-prod").await;
    node.app_on("stage-0", "ever-prj_1-staging").await;
    node.routes.containers("prod/res_a/web", &["web-0"]);
    node.routes.containers("staging/res_a/web", &["stage-0"]);
    let one = node.program(1);
    let applier = Arc::new(node.applier());
    assert!(
        applier
            .apply(&wanted('a'))
            .await
            .unwrap()
            .networks
            .is_empty()
    );
    assert_eq!(node.on("ever-app-gateway-1").await, ["ever-app-gateway"]);

    // An app comes.
    let at_prod = routes(vec![route("web", "prod/res_a/web", true)], Vec::new());
    node.routes.set(at_prod, &PROCESSES);
    applier.rejoin().await.unwrap();
    let members = node.members_of("ever-gw-prj_1-prod").await.unwrap();
    assert_eq!(members, ["ever-app-gateway-1", "web-0"]);

    // A new replica joins once an apply wakes the gateway.
    let following = applier.clone();
    let stop = tokio_util::sync::CancellationToken::new();
    let until = stop.clone();
    let task = tokio::spawn(async move { following.rejoin_until(&until).await });
    node.app_on("web-1", "ever-prj_1-prod").await;
    node.routes
        .containers("prod/res_a/web", &["web-0", "web-1"]);
    applier.changed().notify_one();
    let joined = async {
        while node.members_of("ever-gw-prj_1-prod").await.unwrap().len() < 3 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(5), joined)
        .await
        .expect("the new replica joins");
    stop.cancel();
    task.await.unwrap();

    // It moves: the old internal network goes once its members left.
    let at_staging = routes(vec![route("web", "staging/res_a/web", true)], Vec::new());
    node.routes.set(at_staging, &PROCESSES);
    let _ = node.engine.take_calls();
    applier.rejoin().await.unwrap();
    assert!(node.network("ever-gw-prj_1-prod").await.is_none());
    let calls = node.engine.take_calls();
    let at = |call: &str| calls.iter().position(|c| c == call).unwrap();
    for member in ["ever-app-gateway-1", "web-0", "web-1"] {
        assert!(
            at(&format!("disconnect {member} ever-gw-prj_1-prod"))
                < at("remove network ever-gw-prj_1-prod"),
            "{calls:?}"
        );
    }
    let members = node.members_of("ever-gw-prj_1-staging").await.unwrap();
    assert_eq!(members, ["ever-app-gateway-1", "stage-0"]);
    assert_eq!(node.on("web-0").await, ["ever-prj_1-prod"]);

    // Its environment goes (the workloads removed it and its containers): so does its own.
    let stage = node.engine.containers().await.unwrap();
    let stage = stage
        .iter()
        .find(|c| c.name == "stage-0")
        .unwrap()
        .id
        .clone();
    node.engine.remove(&stage).await.unwrap();
    let staging = node.network("ever-prj_1-staging").await.unwrap();
    node.engine.remove_network(&staging.id).await.unwrap();
    applier.rejoin().await.unwrap();
    assert!(node.network("ever-gw-prj_1-staging").await.is_none());
    assert_eq!(node.on("ever-app-gateway-1").await, ["ever-app-gateway"]);
    assert!(
        node.engine.spec("ever-app-gateway-2").is_none(),
        "no switch"
    );
    one.abort();
}

/// A network of the gateway's name that is not the gateway's (an
/// ordinary bridge, say) is refused, and nothing joins it: not as its own network, not as an
/// environment's internal one.
#[tokio::test]
async fn a_network_of_the_gateways_name_that_is_not_its_is_refused() {
    let bridge = BTreeMap::from([(
        ever_one_node_proto::runtime::MANAGED.to_owned(),
        "true".to_owned(),
    )]);
    // Its own network's name, taken by a bridge.
    let node = Node::new("", true).await;
    node.engine
        .create_network("ever-app-gateway", &bridge, false)
        .await
        .unwrap();
    let one = node.program(1);
    let refused = node.applier().apply(&wanted('a')).await.unwrap_err();
    assert_eq!(refused.code, "failed", "{refused:?}");
    let why = "the network ever-app-gateway is not the app gateway's";
    assert!(refused.message.contains(why), "{refused:?}");
    assert!(
        node.engine.spec("ever-app-gateway-1").is_none(),
        "none made"
    );
    one.abort();

    // An environment's internal name, taken by a bridge: an internal network labelled for another
    // environment is no better.
    let node = Node::new("", true).await;
    node.environments().await;
    node.app_on("web-0", "ever-prj_1-prod").await;
    node.app_on("stage-0", "ever-prj_1-staging").await;
    node.engine
        .create_network("ever-gw-prj_1-prod", &bridge, false)
        .await
        .unwrap();
    let other = BTreeMap::from([
        (LABEL.to_owned(), KIND.to_owned()),
        (super::SERVES_LABEL.to_owned(), "ever-prj_2-prod".to_owned()),
    ]);
    node.engine
        .create_network("ever-gw-prj_1-staging", &other, true)
        .await
        .unwrap();
    node.routes.set(
        routes(
            vec![
                route("web", "prod/res_a/web", true),
                route("stage", "staging/res_a/web", true),
            ],
            Vec::new(),
        ),
        &PROCESSES,
    );
    node.routes.containers("prod/res_a/web", &["web-0"]);
    node.routes.containers("staging/res_a/web", &["stage-0"]);
    let one = node.program(1);
    let applier = node.applier();
    for taken in ["ever-gw-prj_1-prod", "ever-gw-prj_1-staging"] {
        let refused = applier.apply(&wanted('a')).await.unwrap_err();
        assert_eq!(refused.code, "failed", "{refused:?}");
        let why = format!("the network {taken} is not the app gateway's");
        assert!(refused.message.contains(&why), "{refused:?}");
        assert!(node.engine.spec("ever-app-gateway-1").is_none(), "removed");
        assert!(node.engine.joined(taken).is_empty(), "{taken}");
        assert!(node.members_of(taken).await.unwrap().is_empty(), "{taken}");
        // The bridge goes; the next apply meets the other one.
        if let Some(n) = node.network(taken).await
            && !n.internal
        {
            node.engine.remove_network(&n.id).await.unwrap();
        }
    }
    assert_eq!(node.on("web-0").await, ["ever-prj_1-prod"]);
    one.abort();
}

/// When the engine does not answer for the containers of an app, the
/// gateway's networks stay as they are (their apps keep the key set) and the apply fails.
#[tokio::test]
async fn a_failed_look_at_the_apps_empties_no_network() {
    let node = Node::new("", true).await;
    node.environments().await;
    node.app_on("web-0", "ever-prj_1-prod").await;
    node.routes.set(
        routes(vec![route("web", "prod/res_a/web", true)], Vec::new()),
        &PROCESSES,
    );
    node.routes.containers("prod/res_a/web", &["web-0"]);
    let one = node.program(1);
    let applier = node.applier();
    applier.apply(&wanted('a')).await.unwrap();
    let members = node.members_of("ever-gw-prj_1-prod").await.unwrap();
    assert_eq!(members, ["ever-app-gateway-1", "web-0"]);

    node.routes
        .broken
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let _ = node.engine.take_calls();
    let error = applier.rejoin().await.unwrap_err();
    assert!(error.contains("does not answer"), "{error}");
    let refused = applier.apply(&wanted('a')).await.unwrap_err();
    assert_eq!(refused.code, "failed", "{refused:?}");
    let calls = node.engine.take_calls();
    assert!(
        !calls
            .iter()
            .any(|c| c.starts_with("disconnect") || c.starts_with("remove")),
        "{calls:?}"
    );
    let members = node.members_of("ever-gw-prj_1-prod").await.unwrap();
    assert_eq!(members, ["ever-app-gateway-1", "web-0"], "as it was");
    one.abort();
}

impl Node {
    /// Whether `applier` finds the networks of its apps private with `state`'s routes.
    async fn private_with(
        &self,
        applier: &super::apply::GatewayNode,
        state: ever_one_edge_api::EdgeState,
    ) -> bool {
        self.routes.set(state, &PROCESSES);
        applier.look().await.unwrap().private_network
    }
}

/// Decision 9: `privateNetwork` is false once any way into a network of the gateway's apps
/// skips it: an HTTP route of another gate, a layer-4 route, or a port of the host. A way into
/// another network does not count, nor a route the gateway decides.
#[tokio::test]
async fn a_way_past_the_gateway_makes_its_networks_not_private() {
    let node = Node::new("", true).await;
    node.environments().await;
    let applier = node.applier();
    let gated = || route("web", "prod/res_a/web", true);
    assert!(
        node.private_with(&applier, routes(vec![gated()], Vec::new()))
            .await
    );
    assert!(
        node.private_with(
            &applier,
            routes(
                vec![gated(), route("admin", "prod/res_b/db", true)],
                Vec::new()
            )
        )
        .await,
        "a route the gateway decides"
    );
    assert!(
        !node
            .private_with(
                &applier,
                routes(
                    vec![gated(), route("db", "prod/res_b/db", false)],
                    Vec::new()
                )
            )
            .await,
        "an HTTP route of another gate"
    );
    assert!(
        !node
            .private_with(
                &applier,
                routes(vec![gated()], vec![l4("res_b/pg", "prod/res_b/db")])
            )
            .await,
        "a layer-4 route"
    );
    assert!(
        node.private_with(
            &applier,
            routes(
                vec![gated(), route("other", "prod/res_c/web", false)],
                vec![l4("res_c/pg", "prod/res_c/web")]
            )
        )
        .await,
        "ways into another project's network"
    );
    node.app_on("ever-prj_2-prod-web", "ever-prj_2-prod").await;
    node.engine.publish("ever-prj_2-prod-web");
    assert!(
        node.private_with(&applier, routes(vec![gated()], Vec::new()))
            .await,
        "a port of the host on another network"
    );
    node.app_on("ever-prj_1-prod-db", "ever-prj_1-prod").await;
    node.engine.publish("ever-prj_1-prod-db");
    assert!(
        !node
            .private_with(&applier, routes(vec![gated()], Vec::new()))
            .await,
        "a port of the host"
    );
}

/// `app_gateway.look` says what serves and where its apps are, and starts nothing.
#[tokio::test]
async fn the_look_says_what_serves_and_changes_nothing() {
    use crate::link::CommandHandler as _;
    let node = Node::new("", true).await;
    node.environments().await;
    node.routes.set(
        routes(vec![route("web", "prod/res_a/web", true)], Vec::new()),
        &PROCESSES,
    );
    let applier = Arc::new(node.applier());
    let look = super::apply::GatewayLookCommand(applier.clone());
    let command = ever_one_node_proto::command::Command {
        id: "cmd_1".into(),
        key: "k1".into(),
        name: "app_gateway.look".into(),
        payload: serde_json::json!({}),
        expires_at_ms: None,
        principal: None,
        plan: None,
        sig: None,
    };
    let looked = |outcome: ever_one_node_proto::command::Outcome| match outcome {
        ever_one_node_proto::command::Outcome::Ok { value } => value,
        other => panic!("{other:?}"),
    };
    let before = looked(look.handle(&command).await);
    assert_eq!(
        before,
        serde_json::json!({
            "serving": null,
            "privateNetwork": true,
            "networks": ["ever-prj_1-prod"],
        })
    );
    assert!(node.running().await.is_empty(), "nothing started");
    let one = node.program(1);
    let first = wanted('a');
    applier.apply(&first).await.unwrap();
    let after = looked(look.handle(&command).await);
    assert_eq!(after["serving"]["generation"], 1);
    assert_eq!(after["serving"]["digest"], first.digest.as_str());
    // Enhanced reads bind the entire pin and identity, never just the image.
    // This fake route source cannot attest either scope and so fails closed.
    let mut scoped = command.clone();
    let scope = serde_json::json!({"scope":"env/res","route":{}});
    scoped.payload = serde_json::json!({"check":{"gateway":first,"network":"ever-prj_1-prod","routes":[scope,scope]}});
    let inspection = looked(look.handle(&scoped).await);
    assert_eq!(inspection["status"], after);
    assert_eq!(inspection["gateway"], "bound");
    assert_eq!(
        inspection["routes"],
        serde_json::json!(["conflict", "conflict"])
    );
    assert_eq!(inspection["ready"], false);
    scoped.payload["check"]["gateway"]["config"]["pin"]["owner"] = "cp_other".into();
    assert_eq!(looked(look.handle(&scoped).await)["gateway"], "conflict");
    // Its container gone, nothing serves.
    let gone = node.engine.containers().await.unwrap();
    let gone = gone
        .iter()
        .find(|c| c.name == "ever-app-gateway-1")
        .unwrap();
    node.engine.stop(&gone.id, 0).await.unwrap();
    node.engine.remove(&gone.id).await.unwrap();
    let after = looked(look.handle(&command).await);
    assert!(after["serving"].is_null(), "{after}");
    one.abort();
}

/// What One asked for is written before the switch, so a node that
/// cannot write it fails the apply while the generation before still serves; and the gateway's id
/// kept beside it refuses another gateway when `wanted.json` was set aside.
#[tokio::test]
async fn what_one_asked_for_is_written_before_the_switch() {
    let node = Node::new("", true).await;
    let one = node.program(1);
    let applier = node.applier();
    let first = wanted('a');
    assert_eq!(applier.apply(&first).await.unwrap().generation, 1);
    let config = node.config.state_dir.join("config");
    assert_eq!(
        std::fs::read_to_string(config.join("gateway")).unwrap(),
        "gtw_1"
    );
    // The file cannot be written beside its place: nothing switches.
    std::fs::create_dir(config.join("wanted.next")).unwrap();
    let refused = applier.apply(&wanted('b')).await.unwrap_err();
    assert_eq!(refused.code, "failed", "{refused:?}");
    assert!(refused.message.contains("wanted.json"), "{refused:?}");
    assert!(
        node.engine.spec("ever-app-gateway-2").is_none(),
        "none made"
    );
    assert!(
        !config.join("gateway.next").exists(),
        "the files written go"
    );
    let looked = applier.look().await.unwrap();
    assert_eq!(looked.serving.map(|serving| serving.generation), Some(1));
    let kept = std::fs::read_to_string(config.join("wanted.json")).unwrap();
    assert_eq!(
        serde_json::from_str::<ever_one_node_proto::gateway::GatewayApply>(&kept).unwrap(),
        first
    );
    std::fs::remove_dir(config.join("wanted.next")).unwrap();
    // `wanted.json` lost: the gateway's id still refuses another gateway, and the pin is fixed.
    std::fs::write(config.join("wanted.json"), b"{ not json").unwrap();
    let mut other_gateway = wanted('b');
    other_gateway.config.gateway = "gtw_2".into();
    let refused = applier.apply(&other_gateway).await.unwrap_err();
    assert_eq!(refused.code, "conflict", "{refused:?}");
    assert!(refused.message.contains("gtw_1"), "{refused:?}");
    assert!(config.join("wanted.unread").exists());
    let mut other_pin = wanted('b');
    other_pin.config.pin.owner = "cp_2".into();
    let refused = applier.apply(&other_pin).await.unwrap_err();
    assert_eq!(refused.code, "conflict", "{refused:?}");
    // The next apply of the same gateway serves, and both files take their places.
    let two = node.program(2);
    let next = wanted('b');
    assert_eq!(applier.apply(&next).await.unwrap().generation, 2);
    let kept = std::fs::read_to_string(config.join("wanted.json")).unwrap();
    assert_eq!(
        serde_json::from_str::<ever_one_node_proto::gateway::GatewayApply>(&kept).unwrap(),
        next
    );
    assert_eq!(node.mode_of("config/gateway").2, 0o600);
    assert_eq!(node.mode_of("config/wanted.json").2, 0o600);
    one.abort();
    two.abort();
}

/// The rejoin removes only an internal network that is the gateway's
/// in every way; one with its labels but not internal, or internal but named otherwise, stays with
/// its members.
#[tokio::test]
async fn the_rejoin_leaves_networks_that_are_not_the_gateways_in_every_way() {
    let node = Node::new("", true).await;
    node.environments().await;
    node.app_on("web-0", "ever-prj_1-prod").await;
    node.routes.set(
        routes(vec![route("web", "prod/res_a/web", true)], Vec::new()),
        &PROCESSES,
    );
    node.routes.containers("prod/res_a/web", &["web-0"]);
    let labelled = |serves: &str| {
        BTreeMap::from([
            (LABEL.to_owned(), KIND.to_owned()),
            (super::SERVES_LABEL.to_owned(), serves.to_owned()),
        ])
    };
    let made = [
        // The gateway's labels and the name it gives that environment, but not internal.
        ("ever-gw-prj_2-prod", "ever-prj_2-prod", false, "odd-0"),
        // Internal with its labels, but named otherwise.
        ("ever-gw-elsewhere", "ever-prj_1-staging", true, "odd-1"),
        // The gateway's in every way, for an environment with nothing behind it: it goes.
        (
            "ever-gw-prj_1-staging",
            "ever-prj_1-staging",
            true,
            "gone-0",
        ),
    ];
    for (name, serves, internal, member) in made {
        node.engine
            .create_network(name, &labelled(serves), internal)
            .await
            .unwrap();
        node.app_on(member, name).await;
    }
    let one = node.program(1);
    let applier = node.applier();
    applier.apply(&wanted('a')).await.unwrap();
    applier.rejoin().await.unwrap();
    let names: Vec<String> = node
        .engine
        .networks()
        .await
        .unwrap()
        .into_iter()
        .map(|n| n.name)
        .collect();
    assert!(names.iter().any(|n| n == "ever-gw-prj_2-prod"), "{names:?}");
    assert!(names.iter().any(|n| n == "ever-gw-elsewhere"), "{names:?}");
    assert!(
        !names.iter().any(|n| n == "ever-gw-prj_1-staging"),
        "{names:?}"
    );
    assert_eq!(node.on("odd-0").await, ["ever-gw-prj_2-prod"]);
    assert_eq!(node.on("odd-1").await, ["ever-gw-elsewhere"]);
    assert_eq!(
        node.on("web-0").await,
        ["ever-gw-prj_1-prod", "ever-prj_1-prod"]
    );
    one.abort();
}

/// After the agent stopped between a switch and the write of what One
/// asked for, a resume takes only a generation of the image `wanted.json` names; one of another
/// image is replaced by a switch, and what serves is what the file says. A generation of that
/// image older than the newest that runs is not taken either: the switch was retiring it.
#[tokio::test]
async fn a_resume_takes_only_a_generation_of_the_image_asked_for() {
    let node = Node::new("", true).await;
    let one = node.program(1);
    let two = node.program(2);
    let three = node.program(3);
    let applier = node.applier();
    let first = wanted('a');
    assert_eq!(applier.apply(&first).await.unwrap().generation, 1);
    let labelled = node.engine.spec("ever-app-gateway-1").unwrap();
    assert_eq!(labelled.labels.get(super::IMAGE), Some(&first.digest));
    assert_eq!(applier.apply(&wanted('b')).await.unwrap().generation, 2);
    // The switch retires generation 1; the agent stopped before its stop came, so generation 1
    // of the first image still runs beside generation 2, and listens.
    for _ in 0..500 {
        if node.engine.spec("ever-app-gateway-1").is_none() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let id = node.engine.create(&labelled).await.unwrap();
    node.engine.start(&id).await.unwrap();
    // `wanted.json` did not take its place: it still names the first image.
    let config = node.config.state_dir.join("config");
    std::fs::write(
        config.join("wanted.json"),
        serde_json::to_vec(&first).unwrap(),
    )
    .unwrap();
    let again = node.applier();
    assert_eq!(again.resume().await.unwrap(), Some(3));
    let made = node.engine.spec("ever-app-gateway-3").unwrap();
    assert_eq!(made.image, first.digest);
    let serving = again.look().await.unwrap().serving.unwrap();
    assert_eq!((serving.generation, serving.digest), (3, first.digest));
    assert_eq!(node.told.last(), "/run/ever-edge/gateway/apps-3.sock");
    one.abort();
    two.abort();
    three.abort();
}
