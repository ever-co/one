//! The node's app gateway (spec 088 decisions 8, 11 and 19): a platform container labelled
//! `ever.edge=app-gateway` beside Caddy, never `ever.managed` (the workloads' reconcile leaves it
//! alone), on internal networks of its own. Caddy hands each request of an `app` route to the
//! gateway's front socket; what the gateway lets in goes to Caddy's inner listener, which serves the route as
//! compiled.
//!
//! **Sockets.** Both live in folders of the edge's run directory, and only the edge's group
//! reaches them: the group [`EDGE_GROUP`], whose one member is the gateway's user
//! [`GATEWAY_USER`] (its primary group). Caddy runs as root with that group
//! ([`super::container::Config::edge_gid`]); the agent is root on the host. The agent refuses a
//! folder that is a link, belongs to anyone else, or has other bits, and refuses the group when any
//! other account is in it ([`accounts`]).
//!
//! | folder (in the run directory) | owner | mode | holds |
//! |---|---|---|---|
//! | `gateway/` | gateway's user, edge's group | 0750 | `apps-<n>.sock` (0660), the gateway listens |
//! | `inner/` | root, edge's group | 2750 | `inner.sock` (0660), Caddy listens |
//!
//! **Switch without loss** (decision 11). [`AppGateway::switch`] starts generation `n + 1` with its
//! own socket; it is ready when the socket accepts (the program binds it only after its policy and
//! keys are loaded). Then the edge's front link (`apps.sock` in the run directory, the agent's) moves
//! to that socket: Caddy connects anew for each request, so new requests go there, those under way
//! finish where they are, and Caddy's configuration, with the callers' connections, stays as it is
//! ([`ever_one_edge_caddy::FRONT_LINK`]). Generation `n` gets `SIGTERM` and drains: what is open
//! may stay [`DRAIN_MOST`], then the engine ends it, and the agent removes it and its socket. A new
//! one that does not get ready is removed and the one before keeps serving.
//!
//! **State.** `<state>/app-gateway/` (root, 0755) is the gateway's `/var/lib/ever-app-gateway`:
//! `config/` (root, 0755: `pin.json`, and `keys`, 0400 the gateway's user's, which the install
//! writes), `store/` (the gateway's user's alone, 0700: the store file, which two generations share
//! during a switch) and `copies/` (the same: the daily copy of the store, decision 19, which H15 keeps
//! with the platform's state).
//!
//! **The link** (plan section 3, L6). A gateway on a node reaches One only through the agent, over
//! `<state>/app-gateway/link/one.sock` ([`relay`]), which carries its signed requests on as they
//! came and adds nothing. Only the gateway's container mounts that folder, and only the gateway's
//! user may connect. [`apply`] runs what One asks for (`app_gateway.apply`).
//!
//! **Its networks**. The gateway is never on an environment's own network: that one is a
//! bridge with a way out, and every port of every process in it. It is made on its own network,
//! named as it is ([`Config::name`], `ever-app-gateway`), internal (no way out) and labelled
//! `ever.edge=app-gateway`, never `ever.managed`, where it is alone. For each environment network
//! `E` with processes behind it (an `app` route leads to them), the agent makes the internal
//! network `ever-gw-…` ([`internal_network`]), where only the gateway (as [`SERVICES_ALIAS`]) and
//! the containers of those processes are. A network of that name is used only when it is the
//! gateway's (internal, labelled, for that environment); any other is refused and nothing joins
//! it. A new generation joins them before it starts; [`AppGateway::rejoin`] brings them and their
//! members to what the routes need. Its one TCP
//! listener, [`SERVICES_PORT`], answers only the key set there; the front, the inner listener and
//! the link are local sockets. The workloads' reconcile leaves these networks alone (they are not
//! One's), and a container it removes leaves them with it.

pub mod apply;
pub mod relay;

use std::collections::BTreeMap;
use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use ever_one_edge_caddy::{GATEWAY_FOLDER, INNER_FOLDER, INNER_SOCKET, Layout};
use ever_one_node_proto::runtime::{Limits, Restart, RuntimeSpec, Tmpfs};
use tokio::sync::Mutex;

use super::container::{GROUP_LABEL, LABEL};
use crate::engine::{Container, ContainerSpec, Engine, Mount};

/// The value of [`LABEL`] on the gateway's containers.
pub const KIND: &str = super::container::APP_GATEWAY;
/// The label with a container's generation (1, 2, …): the newest that serves is the gateway.
pub const GENERATION: &str = "ever.app-gateway.generation";
/// The label with the image a generation runs (by digest), so that a resume takes only one of the
/// image One asked for.
pub const IMAGE: &str = "ever.app-gateway.image";
/// The containers' names on a node: `ever-app-gateway-<generation>`.
pub const NAME: &str = "ever-app-gateway";
/// The program in the image.
pub const PROGRAM: &str = "ever-app-gateway";
/// The edge's group (decision 8): its one member is [`GATEWAY_USER`].
pub const EDGE_GROUP: &str = "ever-edge";
/// The gateway's user on the host, whose primary group is [`EDGE_GROUP`]; it logs in nowhere.
pub const GATEWAY_USER: &str = "ever-app-gateway";
/// The mode of the folder of the gateway's front sockets.
pub const GATEWAY_FOLDER_MODE: u32 = 0o750;
/// The mode of the folder of the inner listener's socket: what is made in it gets the edge's group.
pub const INNER_FOLDER_MODE: u32 = 0o2750;
/// How long a new gateway may take to listen. Chosen: its start is the sealing check and the first
/// minute with a store on this disk, a second or two; twenty times that leaves room on a busy node.
pub const READY_MOST: Duration = Duration::from_secs(60);
/// How long the gateway before a switch still gets requests that Caddy took before the switch and
/// had not handed on yet. Chosen: Caddy hands a request on within milliseconds; this is a thousand
/// times that.
pub const SETTLE: Duration = Duration::from_secs(5);
/// What may stay open in a gateway that drains (the program's `DRAIN_MOST`, decision 11).
pub const DRAIN_MOST: Duration = Duration::from_mins(15);
/// Above [`DRAIN_MOST`], for the program to end what it cut and exit before the engine kills it.
pub const STOP_MARGIN: Duration = Duration::from_secs(30);

/// The size of the gateway's `/tmp`. Chosen: the store's engine sorts there only for a copy, and a
/// store of 10,000 sessions is a few MiB.
const TMP_MIB: u32 = 64;
/// Where the run directory's folders are inside the gateway's container (as inside Caddy's).
const IN_RUN: &str = "/run/ever-edge";
/// Where the gateway's state is inside its container.
const IN_STATE: &str = "/var/lib/ever-app-gateway";
/// The folder of the link's socket, in the gateway's state: the agent's (root), with the edge's group,
/// so that the gateway's user may pass and nobody may write but the agent.
pub const LINK_FOLDER: &str = "link";
/// The mode of [`LINK_FOLDER`].
pub const LINK_FOLDER_MODE: u32 = 0o750;
/// The link's socket in [`LINK_FOLDER`]: the gateway's user's alone (mode 0600).
pub const LINK_SOCKET: &str = "one.sock";
/// The services listener's port (decision 7): inside the container, on the networks it
/// joins, never on a port of the host. It answers only the key set.
pub const SERVICES_PORT: u16 = 8787;
/// The gateway's name on each internal network of an environment.
pub const SERVICES_ALIAS: &str = "gateway.ever.internal";
/// The label of an environment's internal network ([`internal_network`]): the environment network
/// it serves.
pub const SERVES_LABEL: &str = "ever.edge.serves";

/// The internal network of the environment network `environment`: the gateway and the
/// containers of the processes behind it, alone. `ever-gw-` and the environment's name without
/// its `ever-` (`ever-prj_1-prod` → `ever-gw-prj_1-prod`): every network of One's starts
/// `ever-prj_`, so no environment's own network can have this name.
#[must_use]
pub fn internal_network(environment: &str) -> String {
    let name = environment.strip_prefix("ever-").unwrap_or(environment);
    format!("ever-gw-{name}")
}

/// What the gateway's apps need: per environment network, the containers of the processes
/// behind the gateway there.
pub type Gated = BTreeMap<String, std::collections::BTreeSet<String>>;

/// Which gateway this is (from its install, spec 088 T17).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Identity {
    /// The gateway (`gtw_…`).
    pub gateway: String,
    /// Its workspace (`wks_…`).
    pub workspace: String,
    /// The host of its home.
    pub home: String,
}

/// How the gateway reaches One: through the agent's socket, signing for One's origin.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Linked {
    /// One's origin (`https://one.example.com`), which every request is signed for.
    pub audience: String,
    /// The image's digest (`sha256:…`), which the reports name.
    pub digest: String,
}

/// How the engine gives the gateway the run directory's two folders.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Sockets {
    /// Each folder bound on its own (a node): the gateway sees these two and nothing else of the
    /// run directory.
    Folders {
        /// The host path of `gateway/`.
        gateway: String,
        /// The host path of `inner/`.
        inner: String,
    },
    /// The run directory's volume, whole (the edge sandbox, whose engine binds no paths of the
    /// agent's).
    RunVolume(String),
}

/// The node's gateway.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    /// The image (by digest).
    pub image: String,
    /// What the image runs: [`PROGRAM`], or a path in [`Config::extra`].
    pub program: String,
    /// Which gateway.
    pub identity: Identity,
    /// The edge's run directory as the agent and Caddy see it.
    pub layout: Layout,
    /// How the engine mounts its folders.
    pub sockets: Sockets,
    /// `<state>/app-gateway` as the agent sees it.
    pub state_dir: PathBuf,
    /// What the engine mounts as that folder.
    pub state_source: String,
    /// The host's `/etc` (accounts and groups).
    pub etc: PathBuf,
    /// Caddy's container's name (it must run with the edge's group).
    pub edge: String,
    /// More mounts (the sandbox's build of the program).
    pub extra: Vec<Mount>,
    /// The containers' names before `-<generation>` ([`NAME`] on a node).
    pub name: String,
    /// How it reaches One; none: it runs on what its store holds.
    pub link: Option<Linked>,
    /// The environment networks whose internal networks a new generation joins before it starts.
    pub join: Vec<String>,
}

impl Config {
    /// A node's: the edge's run directory, `<state>/app-gateway`, `/etc`.
    #[must_use]
    pub fn on_node(
        edge: &super::container::Config,
        state_dir: Option<&Path>,
        image: String,
        identity: Identity,
    ) -> Self {
        let layout = edge.layout();
        let state_dir = state_dir.map_or_else(
            || PathBuf::from("/var/lib/ever-one/app-gateway"),
            |d| d.join("app-gateway"),
        );
        Self {
            image,
            program: PROGRAM.into(),
            identity,
            sockets: Sockets::Folders {
                gateway: layout.gateway_folder().display().to_string(),
                inner: layout.inner_folder().display().to_string(),
            },
            layout,
            state_source: state_dir.display().to_string(),
            state_dir,
            etc: PathBuf::from("/etc"),
            edge: edge.name.clone(),
            extra: Vec::new(),
            name: NAME.into(),
            link: None,
            join: Vec::new(),
        }
    }

    fn socket(generation: u64) -> String {
        format!("apps-{generation}.sock")
    }

    /// The container of `generation`, run as `accounts`'s gateway user with the edge's group.
    #[must_use]
    pub fn spec(&self, generation: u64, accounts: Accounts) -> ContainerSpec {
        let id = &self.identity;
        let socket = Self::socket(generation);
        let fixed: [&str; 21] = [
            "serve",
            "--gateway",
            &id.gateway,
            "--workspace",
            &id.workspace,
            "--home",
            &id.home,
            "--reach",
            "node",
            "--front",
            &format!("socket:{IN_RUN}/{GATEWAY_FOLDER}/{socket}"),
            "--inner",
            &format!("{IN_RUN}/{INNER_FOLDER}/{INNER_SOCKET}"),
            "--pin",
            &format!("{IN_STATE}/config/pin.json"),
            "--keys",
            &format!("{IN_STATE}/config/keys"),
            "--store",
            &format!("file:{IN_STATE}/store/gateway.db"),
            "--copies",
            &format!("{IN_STATE}/copies"),
        ];
        let mut args: Vec<String> = fixed.iter().map(|a| (*a).to_owned()).collect();
        if let Some(link) = &self.link {
            args.extend([
                "--link".to_owned(),
                format!("socket:{IN_STATE}/{LINK_FOLDER}/{LINK_SOCKET}"),
                "--link-audience".to_owned(),
                link.audience.clone(),
                "--digest".to_owned(),
                link.digest.clone(),
            ]);
        }
        // The only listener on TCP: the front, the inner listener and the link are local
        // sockets, and the container is on internal networks alone.
        args.extend(["--services".to_owned(), format!("0.0.0.0:{SERVICES_PORT}")]);
        let mut mounts = match &self.sockets {
            Sockets::Folders { gateway, inner } => vec![
                Mount {
                    source: gateway.clone(),
                    target: format!("{IN_RUN}/{GATEWAY_FOLDER}"),
                    read_only: false,
                },
                Mount {
                    source: inner.clone(),
                    target: format!("{IN_RUN}/{INNER_FOLDER}"),
                    read_only: true,
                },
            ],
            Sockets::RunVolume(volume) => vec![Mount {
                source: volume.clone(),
                target: IN_RUN.into(),
                read_only: false,
            }],
        };
        mounts.push(Mount {
            source: self.state_source.clone(),
            target: IN_STATE.into(),
            read_only: false,
        });
        mounts.extend(self.extra.iter().cloned());
        ContainerSpec {
            name: format!("{}-{generation}", self.name),
            image: self.image.clone(),
            entrypoint: vec![self.program.clone()],
            args,
            env: BTreeMap::new(),
            labels: BTreeMap::from([
                (LABEL.into(), KIND.into()),
                (GENERATION.into(), generation.to_string()),
                (IMAGE.into(), self.image.clone()),
            ]),
            // Its own network, where it is alone.
            network: self.name.clone(),
            alias: String::new(),
            extra_networks: Vec::new(),
            aliases: Vec::new(),
            user: Some(format!("{}:{}", accounts.gateway_uid, accounts.edge_gid)),
            limits: Limits::default(),
            restart: Restart::Always,
            runtime: RuntimeSpec {
                read_only_root: Some(true),
                // It is on every environment's internal network: it never routes between them.
                // A new namespace takes IPv4's forwarding from the host's (on for the engine's
                // bridges), so it is named here; IPv6's starts at 0 in each new namespace, and
                // naming it would stop the gateway on a host whose kernel has no IPv6.
                sysctls: BTreeMap::from([("net.ipv4.ip_forward".to_owned(), "0".to_owned())]),
                // The engine's own temporary files (a copy's sorting), the gateway's alone.
                tmpfs: vec![Tmpfs {
                    path: "/tmp".into(),
                    size_mib: TMP_MIB,
                    uid: Some(accounts.gateway_uid),
                    gid: Some(accounts.edge_gid),
                    mode: Some(0o700),
                }],
                ..RuntimeSpec::default()
            },
            throttles: Vec::new(),
            mounts,
        }
    }
}

/// The host's accounts the gateway runs with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Accounts {
    /// [`GATEWAY_USER`]'s id.
    pub gateway_uid: u32,
    /// [`EDGE_GROUP`]'s id.
    pub edge_gid: u32,
}

/// The id of [`EDGE_GROUP`] in `<etc>/group`, when the host has it (Caddy's group, whatever its
/// members: the gateway checks them before it serves).
#[must_use]
pub fn edge_gid(etc: &Path) -> Option<u32> {
    let groups = std::fs::read_to_string(etc.join("group")).ok()?;
    let mut found = groups
        .lines()
        .filter_map(group_line)
        .filter(|g| g.name == EDGE_GROUP);
    let one = found.next()?;
    found.next().is_none().then_some(one.gid)
}

struct GroupLine<'a> {
    name: &'a str,
    gid: u32,
    members: Vec<&'a str>,
}

fn group_line(line: &str) -> Option<GroupLine<'_>> {
    let mut fields = line.split(':');
    let name = fields.next()?;
    let _password = fields.next()?;
    let gid = fields.next()?.trim().parse().ok()?;
    let members = fields
        .next()
        .unwrap_or("")
        .split(',')
        .map(str::trim)
        .filter(|m| !m.is_empty())
        .collect();
    Some(GroupLine { name, gid, members })
}

struct UserLine<'a> {
    name: &'a str,
    uid: u32,
    gid: u32,
}

fn user_line(line: &str) -> Option<UserLine<'_>> {
    let mut fields = line.split(':');
    let name = fields.next()?;
    let _password = fields.next()?;
    let uid = fields.next()?.trim().parse().ok()?;
    let gid = fields.next()?.trim().parse().ok()?;
    Some(UserLine { name, uid, gid })
}

/// The gateway's user and the edge's group from `<etc>/passwd` and `<etc>/group`, refused unless
/// the group is the edge's alone: it exists once, no other group has its id, its one member (by
/// primary group or by the group's list) is [`GATEWAY_USER`], which exists once, is not root, and
/// shares its id with no account.
///
/// # Errors
/// What is wrong, naming the accounts.
pub fn accounts(etc: &Path) -> Result<Accounts, String> {
    let read = |name: &str| {
        std::fs::read_to_string(etc.join(name))
            .map_err(|e| format!("{}: {}", etc.join(name).display(), e.kind()))
    };
    let (groups, users) = (read("group")?, read("passwd")?);
    let groups: Vec<GroupLine<'_>> = groups.lines().filter_map(group_line).collect();
    let users: Vec<UserLine<'_>> = users.lines().filter_map(user_line).collect();
    let edge: Vec<&GroupLine<'_>> = groups.iter().filter(|g| g.name == EDGE_GROUP).collect();
    let [edge] = edge.as_slice() else {
        return Err(format!(
            "the group `{EDGE_GROUP}` is there {} times, not once (the agent's install makes it)",
            edge.len()
        ));
    };
    let gid = edge.gid;
    if gid == 0 {
        return Err(format!("the group `{EDGE_GROUP}` has the id 0"));
    }
    let shared: Vec<&str> = groups
        .iter()
        .filter(|g| g.gid == gid && g.name != EDGE_GROUP)
        .map(|g| g.name)
        .collect();
    if !shared.is_empty() {
        return Err(format!(
            "the group `{EDGE_GROUP}` shares its id {gid} with {}",
            shared.join(", ")
        ));
    }
    let gateway: Vec<&UserLine<'_>> = users.iter().filter(|u| u.name == GATEWAY_USER).collect();
    let [gateway] = gateway.as_slice() else {
        return Err(format!(
            "the user `{GATEWAY_USER}` is there {} times, not once (the agent's install makes it)",
            gateway.len()
        ));
    };
    let uid = gateway.uid;
    if uid == 0 {
        return Err(format!("the user `{GATEWAY_USER}` has the id 0"));
    }
    if gateway.gid != gid {
        return Err(format!(
            "the user `{GATEWAY_USER}`'s primary group is {}, not `{EDGE_GROUP}`",
            gateway.gid
        ));
    }
    let same_id: Vec<&str> = users
        .iter()
        .filter(|u| u.uid == uid && u.name != GATEWAY_USER)
        .map(|u| u.name)
        .collect();
    if !same_id.is_empty() {
        return Err(format!(
            "the user `{GATEWAY_USER}` shares its id {uid} with {}",
            same_id.join(", ")
        ));
    }
    let mut others: Vec<&str> = users
        .iter()
        .filter(|u| u.gid == gid && u.name != GATEWAY_USER)
        .map(|u| u.name)
        .chain(edge.members.iter().copied().filter(|m| *m != GATEWAY_USER))
        .collect();
    others.sort_unstable();
    others.dedup();
    if !others.is_empty() {
        return Err(format!(
            "the group `{EDGE_GROUP}` reaches the gateway's sockets and must hold `{GATEWAY_USER}` \
             alone; it also holds {}",
            others.join(", ")
        ));
    }
    Ok(Accounts {
        gateway_uid: uid,
        edge_gid: gid,
    })
}

/// Makes `path` a folder of `uid`, `gid` and `mode` when it is not there, then refuses it unless it
/// is exactly that: a folder (not a link), that owner and group, those bits and no others.
///
/// # Errors
/// What is wrong with it.
pub fn folder(path: &Path, uid: u32, gid: u32, mode: u32) -> Result<(), String> {
    let at = path.display();
    match std::fs::symlink_metadata(path) {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            std::fs::create_dir(path).map_err(|e| format!("{at}: {e}"))?;
            std::os::unix::fs::chown(path, Some(uid), Some(gid))
                .map_err(|e| format!("{at}: {e}"))?;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
                .map_err(|e| format!("{at}: {e}"))?;
        }
        Err(e) => return Err(format!("{at}: {e}")),
    }
    let meta = std::fs::symlink_metadata(path).map_err(|e| format!("{at}: {e}"))?;
    if !meta.file_type().is_dir() {
        return Err(format!("{at} is not a folder"));
    }
    if (meta.uid(), meta.gid()) != (uid, gid) {
        return Err(format!(
            "{at} belongs to {}:{}, not {uid}:{gid}",
            meta.uid(),
            meta.gid()
        ));
    }
    let bits = meta.mode() & 0o7777;
    if bits != mode {
        return Err(format!("{at} has the mode {bits:o}, not {mode:o}"));
    }
    Ok(())
}

/// The agent's own user and group (root on a node).
fn agent() -> (u32, u32) {
    (
        nix::unistd::geteuid().as_raw(),
        nix::unistd::getegid().as_raw(),
    )
}

/// Refuses `path` unless it is a folder of the agent's that only the agent may change.
fn agent_folder(path: &Path) -> Result<(), String> {
    let at = path.display();
    let meta = std::fs::symlink_metadata(path).map_err(|e| format!("{at}: {e}"))?;
    if !meta.file_type().is_dir() || meta.uid() != agent().0 || meta.mode() & 0o022 != 0 {
        return Err(format!(
            "{at} must be a folder of the agent's that only the agent may change"
        ));
    }
    Ok(())
}

/// What sends the routes of `app` to the gateway's front socket.
#[async_trait]
pub trait Front: Send + Sync {
    /// New requests go to `socket` (as the edge proxy sees it), or to none; those under way finish
    /// where they are.
    async fn hand_to(&self, socket: Option<String>) -> Result<(), String>;
}

#[async_trait]
impl Front for ever_one_edge_caddy::CaddyEdge {
    async fn hand_to(&self, socket: Option<String>) -> Result<(), String> {
        self.front(socket).await.map_err(|e| e.to_string())
    }
}

/// A container of the gateway.
#[derive(Debug, Clone)]
struct Generation {
    number: u64,
    container: Container,
}

/// The node's app gateway: its containers, its sockets, its switch.
pub struct AppGateway {
    engine: Arc<dyn Engine>,
    front: Arc<dyn Front>,
    config: Config,
    ready_most: Duration,
    settle: Duration,
    grace: Duration,
    /// One switch at a time.
    switching: Mutex<()>,
    /// The gateways that drain, until they are removed.
    retiring: Mutex<Vec<tokio::task::JoinHandle<()>>>,
}

impl AppGateway {
    /// The gateway of `config` on `engine`, handed requests by `front`.
    #[must_use]
    pub fn new(engine: Arc<dyn Engine>, front: Arc<dyn Front>, config: Config) -> Self {
        Self {
            engine,
            front,
            config,
            ready_most: READY_MOST,
            settle: SETTLE,
            grace: DRAIN_MOST + STOP_MARGIN,
            switching: Mutex::new(()),
            retiring: Mutex::new(Vec::new()),
        }
    }

    /// Other waits than [`READY_MOST`], [`SETTLE`] and [`DRAIN_MOST`] with [`STOP_MARGIN`].
    #[must_use]
    pub const fn timing(mut self, ready: Duration, settle: Duration, grace: Duration) -> Self {
        self.ready_most = ready;
        self.settle = settle;
        self.grace = grace;
        self
    }

    /// The gateway's containers, the oldest first.
    async fn generations(&self) -> Result<Vec<Generation>, String> {
        let containers = self.engine.containers().await.map_err(|e| e.to_string())?;
        let mut ours: Vec<Generation> = containers
            .into_iter()
            .filter(|c| c.labels.get(LABEL).map(String::as_str) == Some(KIND))
            .filter(|c| c.name.starts_with(&format!("{}-", self.config.name)))
            .filter_map(|c| {
                let number = c.labels.get(GENERATION)?.parse().ok()?;
                Some(Generation {
                    number,
                    container: c,
                })
            })
            .collect();
        ours.sort_by_key(|g| g.number);
        Ok(ours)
    }

    /// The accounts, once they, the edge's group on Caddy and the folders are as they must be (the
    /// folders that are missing made). [`AppGateway::switch`] starts with it.
    ///
    /// # Errors
    /// What is not as it must be.
    pub async fn ready_to_serve(&self) -> Result<Accounts, String> {
        let accounts = accounts(&self.config.etc)?;
        let containers = self.engine.containers().await.map_err(|e| e.to_string())?;
        let edge = containers.iter().find(|c| {
            c.name == self.config.edge && c.labels.get(LABEL).map(String::as_str) == Some("caddy")
        });
        self.prepare(accounts, edge.filter(|c| c.state == "running"))?;
        Ok(accounts)
    }

    /// Ends every gateway (after its drain) and sends the routes of `app` nowhere: they answer 503.
    ///
    /// # Errors
    /// The engine or Caddy does not answer.
    pub async fn end(&self) -> Result<(), String> {
        let _one = self.switching.lock().await;
        self.front.hand_to(None).await?;
        for g in self.generations().await? {
            self.retire(g).await;
        }
        Ok(())
    }

    /// Checks the accounts, Caddy's group, and the folders, and makes those that are missing.
    fn prepare(&self, accounts: Accounts, edge: Option<&Container>) -> Result<(), String> {
        let gid = accounts.edge_gid.to_string();
        match edge {
            Some(c) if c.labels.get(GROUP_LABEL) == Some(&gid) => {}
            Some(_) => {
                return Err(format!(
                    "the edge `{}` runs without the group `{EDGE_GROUP}`; it gets it when it is \
                     made again",
                    self.config.edge
                ));
            }
            None => return Err(format!("the edge `{}` does not run", self.config.edge)),
        }
        let (uid, gid) = agent();
        agent_folder(&self.config.layout.run_dir)?;
        folder(
            &self.config.layout.gateway_folder(),
            accounts.gateway_uid,
            accounts.edge_gid,
            GATEWAY_FOLDER_MODE,
        )?;
        folder(
            &self.config.layout.inner_folder(),
            uid,
            accounts.edge_gid,
            INNER_FOLDER_MODE,
        )?;
        let state = &self.config.state_dir;
        if let Some(parent) = state.parent() {
            std::fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
        }
        folder(state, uid, gid, 0o755)?;
        folder(&state.join("config"), uid, gid, 0o755)?;
        folder(
            &state.join(LINK_FOLDER),
            uid,
            accounts.edge_gid,
            LINK_FOLDER_MODE,
        )?;
        for own in ["store", "copies"] {
            folder(
                &state.join(own),
                accounts.gateway_uid,
                accounts.edge_gid,
                0o700,
            )?;
        }
        Ok(())
    }

    /// The front socket of `generation`, as the agent sees it.
    fn socket_path(&self, generation: u64) -> PathBuf {
        self.config
            .layout
            .gateway_folder()
            .join(Config::socket(generation))
    }

    /// Whether `generation`'s socket accepts a connection.
    async fn accepts(&self, generation: u64) -> bool {
        tokio::net::UnixStream::connect(self.socket_path(generation))
            .await
            .is_ok()
    }

    /// Waits for `generation` to listen, while its container runs.
    async fn ready(&self, generation: u64, id: &str) -> Result<(), String> {
        let deadline = tokio::time::Instant::now() + self.ready_most;
        loop {
            if self.accepts(generation).await {
                return Ok(());
            }
            let gone = self
                .engine
                .containers()
                .await
                .map_err(|e| e.to_string())?
                .into_iter()
                .find(|c| c.id == id)
                .is_none_or(|c| c.state != "running");
            if gone {
                return Err("it ended before it listened".into());
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(format!(
                    "it did not listen within {} s",
                    self.ready_most.as_secs()
                ));
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    /// The last lines the gateway wrote (it writes no secret values).
    async fn last_lines(&self, id: &str) -> String {
        match self.engine.logs(id, None, Some(20)).await {
            Ok(lines) => lines
                .into_iter()
                .map(|l| l.text)
                .collect::<Vec<_>>()
                .join("\n"),
            Err(e) => format!("(no lines: {e})"),
        }
    }

    /// Ends `generation` after its drain, then removes it and its socket, in the background.
    async fn retire(&self, generation: Generation) {
        let engine = Arc::clone(&self.engine);
        let grace = u32::try_from(self.grace.as_secs()).unwrap_or(u32::MAX);
        let socket = self.socket_path(generation.number);
        let task = tokio::spawn(async move {
            let id = &generation.container.id;
            if generation.container.state == "running"
                && let Err(error) = engine.stop(id, grace).await
            {
                tracing::warn!(%error, generation = generation.number, "the gateway did not stop");
            }
            match engine.remove(id).await {
                Ok(()) => {
                    let _ = tokio::fs::remove_file(&socket).await;
                    tracing::info!(generation = generation.number, "the gateway before is gone");
                }
                Err(error) => {
                    tracing::warn!(%error, generation = generation.number, "the gateway stays");
                }
            }
        });
        let mut retiring = self.retiring.lock().await;
        retiring.retain(|t| !t.is_finished());
        retiring.push(task);
    }

    /// Waits until every gateway that drains is gone.
    pub async fn settled(&self) {
        let tasks = std::mem::take(&mut *self.retiring.lock().await);
        for task in tasks {
            let _ = task.await;
        }
    }

    /// After the agent starts: the newest gateway of this image that listens gets the requests
    /// (or, when none listens yet, the newest of it that runs: the engine restarted it, and it
    /// listens soon); every other one drains. Says its generation, or none when no gateway of this
    /// image runs. A generation made before the image was labelled counts as this image's.
    ///
    /// When the newest generation that runs is of another image (the agent stopped between a
    /// switch and the write of what One asked for), none is taken and nothing changes: the switch
    /// that follows starts this image and drains them all, with no gap. An older generation of
    /// this image is not taken then: the switch was retiring it, and its stop may be under way.
    ///
    /// # Errors
    /// The engine or Caddy does not answer.
    pub async fn resume(&self) -> Result<Option<u64>, String> {
        let _one = self.switching.lock().await;
        let ours = self.generations().await?;
        let this_image = |g: &&Generation| {
            g.container
                .labels
                .get(IMAGE)
                .is_none_or(|image| *image == self.config.image)
        };
        let running: Vec<u64> = ours
            .iter()
            .filter(|g| g.container.state == "running")
            .filter(this_image)
            .map(|g| g.number)
            .collect();
        let newest = ours.iter().rev().find(|g| g.container.state == "running");
        if newest.is_some_and(|g| !this_image(&g)) {
            return Ok(None);
        }
        let mut serving = None;
        for n in running.iter().rev() {
            if self.accepts(*n).await {
                serving = Some(*n);
                break;
            }
        }
        let serving = serving.or_else(|| running.last().copied());
        let socket = serving.map(|n| {
            self.config
                .layout
                .gateway_socket_in_edge(&Config::socket(n))
        });
        self.front.hand_to(socket).await?;
        for g in ours {
            if Some(g.number) != serving {
                self.retire(g).await;
            }
        }
        Ok(serving)
    }

    /// The internal networks of `gated`'s environments, as [`Self::rejoin`] leaves them: each with
    /// the generation that serves, as [`SERVICES_ALIAS`], and the containers of its processes
    /// alone; those of other environments gone, after their members left. Not halfway through a
    /// switch.
    ///
    /// # Errors
    /// The engine does not answer; or it refused a network or a container, or a network of the
    /// gateway's names is not the gateway's. Each of those is skipped and the rest still follow;
    /// the error names all of them.
    pub async fn rejoin(&self, gated: &Gated) -> Result<(), String> {
        let _one = self.switching.lock().await;
        let ours = self.generations().await?;
        let serving = ours.iter().rev().find(|g| g.container.state == "running");
        let gateways: std::collections::BTreeSet<&str> =
            ours.iter().map(|g| g.container.name.as_str()).collect();
        let said = |e: crate::engine::EngineError| e.to_string();
        let mut failed = Vec::new();
        for (environment, apps) in gated {
            // Nothing joins a network that is not the gateway's; the others still follow.
            match self.internal(environment).await {
                Ok(network) => {
                    let serving = serving.map(|g| g.container.name.as_str());
                    self.rejoin_one(&network, apps, serving, &gateways, &mut failed)
                        .await;
                }
                Err(e) => failed.push(e),
            }
        }
        // The internal networks of environments with nothing behind the gateway go: only one that
        // is the gateway's in every way (internal, its label, and the name it gives that
        // environment), and only its members.
        for n in self.engine.networks().await.map_err(said)? {
            let Some(serves) = n.labels.get(SERVES_LABEL) else {
                continue;
            };
            let ours = n.internal
                && n.labels.get(LABEL).map(String::as_str) == Some(KIND)
                && n.name == internal_network(serves);
            if !ours || gated.contains_key(serves) {
                continue;
            }
            let left = self.leave(&n.id).await;
            if let Err(e) = left {
                failed.push(format!("the network {}: {e}", n.name));
            }
        }
        if failed.is_empty() {
            Ok(())
        } else {
            Err(failed.join("; "))
        }
    }

    /// The internal network `network` with the generation that serves and `apps`, and no one else
    /// but the gateway's generations. A container the engine refuses is skipped and noted in
    /// `failed`; the others still follow.
    async fn rejoin_one(
        &self,
        network: &str,
        apps: &std::collections::BTreeSet<String>,
        serving: Option<&str>,
        gateways: &std::collections::BTreeSet<&str>,
        failed: &mut Vec<String>,
    ) {
        let members = match self.engine.members(network).await {
            Ok(members) => members,
            Err(e) => {
                failed.push(format!("the network {network}: {e}"));
                return;
            }
        };
        let on = |name: &str| members.iter().any(|m| m.name == name);
        if let Some(gateway) = serving
            && !on(gateway)
            && let Err(e) = self
                .engine
                .connect(network, gateway, &[SERVICES_ALIAS.to_owned()])
                .await
        {
            failed.push(format!("{gateway} on the network {network}: {e}"));
        }
        for app in apps.iter().filter(|app| !on(app)) {
            if let Err(e) = self.engine.connect(network, app, &[]).await {
                failed.push(format!("{app} on the network {network}: {e}"));
            }
        }
        for m in members
            .iter()
            .filter(|m| !apps.contains(&m.name) && !gateways.contains(m.name.as_str()))
        {
            if let Err(e) = self.engine.disconnect(network, &m.name).await {
                failed.push(format!("{} off the network {network}: {e}", m.name));
            }
        }
    }

    /// The network `id` empty and gone.
    async fn leave(&self, id: &str) -> Result<(), crate::engine::EngineError> {
        for m in self.engine.members(id).await? {
            self.engine.disconnect(id, &m.name).await?;
        }
        self.engine.remove_network(id).await
    }

    /// The network `name` as the gateway's (internal, labelled `labels` with [`LABEL`]), made
    /// unless the engine has it.
    ///
    /// # Errors
    /// The engine does not answer, or has a network of that name that is not the gateway's (not
    /// internal, or labelled otherwise): nothing may join it.
    async fn network(
        &self,
        name: &str,
        mut labels: BTreeMap<String, String>,
    ) -> Result<(), String> {
        labels.insert(LABEL.into(), KIND.into());
        let have = self.engine.networks().await.map_err(|e| e.to_string())?;
        if let Some(n) = have.iter().find(|n| n.name == name) {
            let ours = n.internal && labels.iter().all(|(k, v)| n.labels.get(k) == Some(v));
            return if ours {
                Ok(())
            } else {
                Err(format!(
                    "the network {name} is not the app gateway's (an internal network labelled \
                     {LABEL}={KIND}{}); nothing joins it",
                    labels
                        .get(SERVES_LABEL)
                        .map_or_else(String::new, |e| format!(" and {SERVES_LABEL}={e}"))
                ))
            };
        }
        self.engine
            .create_network(name, &labels, true)
            .await
            .map(|_| ())
            .map_err(|e| format!("the network {name}: {e}"))
    }

    /// The internal network of the environment network `environment`, made unless there.
    async fn internal(&self, environment: &str) -> Result<String, String> {
        let name = internal_network(environment);
        self.network(
            &name,
            BTreeMap::from([(SERVES_LABEL.into(), environment.to_owned())]),
        )
        .await?;
        Ok(name)
    }

    /// The container `id` on the internal networks of [`Config::join`]'s environments.
    async fn join(&self, id: &str) -> Result<(), String> {
        for environment in &self.config.join {
            let network = self.internal(environment).await?;
            self.engine
                .connect(&network, id, &[SERVICES_ALIAS.to_owned()])
                .await
                .map_err(|e| format!("the network {network}: {e}"))?;
        }
        Ok(())
    }

    /// Starts the next generation and, once it listens, hands it the requests; the one before
    /// drains (decision 11). Says the new generation.
    ///
    /// # Errors
    /// The accounts, the edge or a folder is not as it must be, or the new gateway did not listen
    /// (with its last lines): the one before keeps serving.
    pub async fn switch(&self) -> Result<u64, String> {
        let _one = self.switching.lock().await;
        let accounts = self.ready_to_serve().await?;
        let before = self.generations().await?;
        let next = before.last().map_or(1, |g| g.number + 1);
        let socket = self.socket_path(next);
        let _ = tokio::fs::remove_file(&socket).await;
        self.engine
            .pull(&self.config.image)
            .await
            .map_err(|e| e.to_string())?;
        // Its own network first: internal, where it is alone.
        self.network(&self.config.name, BTreeMap::new()).await?;
        let id = self
            .engine
            .create(&self.config.spec(next, accounts))
            .await
            .map_err(|e| e.to_string())?;
        // On the environments' internal networks before its first request, known there as
        // [`SERVICES_ALIAS`]; its services listener answers only the key set.
        let joined = self.join(&id).await;
        let started = match joined {
            Ok(()) => match self.engine.start(&id).await {
                Ok(()) => self.ready(next, &id).await,
                Err(e) => Err(e.to_string()),
            },
            Err(e) => Err(e),
        };
        let handed = match started {
            Ok(()) => {
                let in_edge = self
                    .config
                    .layout
                    .gateway_socket_in_edge(&Config::socket(next));
                self.front.hand_to(Some(in_edge)).await
            }
            Err(e) => Err(format!("{e}:\n{}", self.last_lines(&id).await)),
        };
        if let Err(error) = handed {
            let _ = self.engine.stop(&id, 0).await;
            let _ = self.engine.remove(&id).await;
            let _ = tokio::fs::remove_file(&socket).await;
            return Err(format!("the gateway {next}: {error}"));
        }
        tracing::info!(generation = next, "the app gateway serves");
        tokio::time::sleep(self.settle).await;
        for g in before {
            self.retire(g).await;
        }
        Ok(next)
    }
}

#[cfg(test)]
mod tests;
