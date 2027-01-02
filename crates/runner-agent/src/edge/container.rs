//! Caddy's container on the node (spec 027 / H06 decision 1): labelled `ever.edge=caddy` and
//! never `ever.managed` (the workloads' reconcile leaves it alone), on the host's network, its
//! admin API on a unix socket in the run directory from its first second (a bootstrap
//! configuration, never the default TCP admin port), its data directory bound so the
//! certificates it obtains survive a restart.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use ever_one_edge_caddy::{ADMIN_SOCKET, Admin, INNER_SOCKET};
use ever_one_node_proto::runtime::{Limits, Restart, RuntimeSpec};
use serde_json::json;

use super::Start;
use crate::engine::{ContainerSpec, Engine, HOST_NETWORK, Mount};

/// Caddy 2.11.9 (Apache-2.0), by digest.
pub const IMAGE: &str =
    "caddy:2.11.9@sha256:4e2425f6009577e7c651010f16679c28f7d12df3e7b1914f941a7a3370746b3c";
/// The container's name.
pub const NAME: &str = "ever-edge";
/// The label that marks it (`caddy`).
pub const LABEL: &str = "ever.edge";
/// The value of [`LABEL`] on the node's app gateway's containers (spec 088).
pub const APP_GATEWAY: &str = "app-gateway";
/// The label that names the group Caddy runs with, when it runs with the edge's group.
pub const GROUP_LABEL: &str = "ever.edge.group";
/// The bootstrap configuration's file name in the run directory.
const BOOTSTRAP: &str = "bootstrap.json";

/// Where Caddy's directories are.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    /// The container's name ([`NAME`] on a node).
    pub name: String,
    /// The image.
    pub image: String,
    /// The run directory (admin socket, bootstrap, extra roots) as the agent sees it.
    pub run_dir: PathBuf,
    /// What the engine mounts as the run directory (a host path, or a volume in a sandbox).
    pub run_source: String,
    /// The run directory inside the container.
    pub run_in_edge: String,
    /// Caddy's data directory as the agent sees it.
    pub data_dir: PathBuf,
    /// What the engine mounts as the data directory.
    pub data_source: String,
    /// The edge's group (spec 088 decision 8), when the host has it: Caddy runs as root with this
    /// group, which reaches the app gateway's front sockets and owns the inner listener's.
    pub edge_gid: Option<u32>,
}

impl Config {
    /// A node's layout: `/run/ever-one/edge` (tmpfs on systemd hosts) and `<state>/edge`.
    #[must_use]
    pub fn on_node(state_dir: Option<&std::path::Path>) -> Self {
        let run_dir = PathBuf::from("/run/ever-one/edge");
        let data_dir = state_dir.map_or_else(
            || PathBuf::from("/var/lib/ever-one/edge"),
            |d| d.join("edge"),
        );
        Self {
            name: NAME.into(),
            image: IMAGE.into(),
            run_source: run_dir.display().to_string(),
            run_in_edge: "/run/ever-edge".into(),
            data_source: data_dir.display().to_string(),
            run_dir,
            data_dir,
            edge_gid: None,
        }
    }

    /// Caddy with the edge's group `gid` (see [`Config::edge_gid`]).
    #[must_use]
    pub const fn with_edge_group(mut self, gid: Option<u32>) -> Self {
        self.edge_gid = gid;
        self
    }

    /// The value of [`GROUP_LABEL`] the container has when it was made from this configuration.
    fn group_label(&self) -> Option<String> {
        self.edge_gid.map(|gid| gid.to_string())
    }

    /// The provider's view of these directories.
    #[must_use]
    pub fn layout(&self) -> ever_one_edge_caddy::Layout {
        ever_one_edge_caddy::Layout {
            run_dir: self.run_dir.clone(),
            run_dir_in_edge: self.run_in_edge.clone(),
            data_dir: Some(self.data_dir.clone()),
        }
    }

    /// The container.
    #[must_use]
    pub fn spec(&self) -> ContainerSpec {
        let run = self.run_in_edge.trim_end_matches('/');
        ContainerSpec {
            name: self.name.clone(),
            image: self.image.clone(),
            entrypoint: vec!["caddy".into()],
            args: vec![
                "run".into(),
                "--config".into(),
                format!("{run}/{BOOTSTRAP}"),
            ],
            env: BTreeMap::from([
                ("XDG_DATA_HOME".into(), "/data".into()),
                ("XDG_CONFIG_HOME".into(), "/config".into()),
            ]),
            labels: {
                let mut labels = BTreeMap::from([(LABEL.into(), "caddy".into())]);
                if let Some(gid) = self.group_label() {
                    labels.insert(GROUP_LABEL.into(), gid);
                }
                labels
            },
            network: HOST_NETWORK.into(),
            alias: String::new(),
            extra_networks: Vec::new(),
            aliases: Vec::new(),
            // Root without the capabilities that pass file permissions (the engine drops them):
            // the group decides what Caddy may open of the gateway's.
            user: self.edge_gid.map(|gid| format!("0:{gid}")),
            limits: Limits::default(),
            restart: Restart::Always,
            // The engine drops every capability: on the host's network, binding ports below 1024
            // (the edge's 80 and 443) takes this one back. An edge image built with `xcaddy` also
            // carries it as a file capability, and without it such a binary does not start at all.
            runtime: RuntimeSpec {
                cap_add: vec!["NET_BIND_SERVICE".into()],
                ..RuntimeSpec::default()
            },
            throttles: Vec::new(),
            mounts: vec![
                Mount {
                    source: self.run_source.clone(),
                    target: run.into(),
                    read_only: false,
                },
                Mount {
                    source: self.data_source.clone(),
                    target: "/data".into(),
                    read_only: false,
                },
            ],
        }
    }

    /// The bootstrap configuration: the admin API on the socket, nothing persisted.
    #[must_use]
    pub fn bootstrap(&self) -> serde_json::Value {
        json!({
            "admin": {
                "listen": format!("unix/{}/{ADMIN_SOCKET}", self.run_in_edge.trim_end_matches('/')),
                "config": { "persist": false },
            },
        })
    }
}

/// Starts Caddy's container when its admin API does not answer.
pub struct CaddyStart {
    engine: Arc<dyn Engine>,
    admin: Arc<dyn Admin>,
    config: Config,
    wait: Duration,
}

impl CaddyStart {
    /// Caddy on `engine`, reached through `admin`.
    #[must_use]
    pub fn new(engine: Arc<dyn Engine>, admin: Arc<dyn Admin>, config: Config) -> Self {
        Self {
            engine,
            admin,
            config,
            wait: Duration::from_secs(30),
        }
    }

    /// Waits at most `wait` for the admin API after a start.
    #[must_use]
    pub const fn waiting(mut self, wait: Duration) -> Self {
        self.wait = wait;
        self
    }

    /// Whether `c` was made from this configuration's image and group.
    fn same(&self, c: &crate::engine::Container) -> bool {
        c.image == self.config.image
            && c.labels.get(GROUP_LABEL) == self.config.group_label().as_ref()
    }

    async fn answers(&self) -> bool {
        matches!(self.admin.call("GET", "/config/", None).await, Ok((200, _)))
    }

    async fn create(&self) -> Result<(), String> {
        let run = &self.config.run_dir;
        tokio::fs::create_dir_all(run)
            .await
            .map_err(|e| format!("{}: {e}", run.display()))?;
        tokio::fs::create_dir_all(&self.config.data_dir)
            .await
            .map_err(|e| format!("{}: {e}", self.config.data_dir.display()))?;
        // A socket left by a container that is gone would refuse the new listener.
        let _ = tokio::fs::remove_file(run.join(ADMIN_SOCKET)).await;
        let inner = self.config.layout().inner_folder().join(INNER_SOCKET);
        let _ = tokio::fs::remove_file(inner).await;
        let bootstrap = serde_json::to_vec(&self.config.bootstrap()).unwrap_or_default();
        tokio::fs::write(run.join(BOOTSTRAP), bootstrap)
            .await
            .map_err(|e| format!("the bootstrap configuration: {e}"))?;
        self.engine
            .pull(&self.config.image)
            .await
            .map_err(|e| e.to_string())?;
        let id = self
            .engine
            .create(&self.config.spec())
            .await
            .map_err(|e| e.to_string())?;
        self.engine.start(&id).await.map_err(|e| e.to_string())
    }
}

#[async_trait]
impl Start for CaddyStart {
    async fn start(&self) -> Result<(), String> {
        if self.answers().await {
            return Ok(());
        }
        let containers = self.engine.containers().await.map_err(|e| e.to_string())?;
        let name = &self.config.name;
        match containers.iter().find(|c| &c.name == name) {
            Some(c) if c.labels.get(LABEL).map(String::as_str) != Some("caddy") => {
                return Err(format!(
                    "a container named `{name}` that the agent did not create holds the name"
                ));
            }
            Some(c) if self.same(c) && c.state == "running" => {}
            Some(c) if self.same(c) => {
                self.engine.start(&c.id).await.map_err(|e| e.to_string())?;
            }
            Some(c) => {
                // Another image (an upgrade) or another group: replaced.
                let _ = self.engine.stop(&c.id, 10).await;
                self.engine.remove(&c.id).await.map_err(|e| e.to_string())?;
                self.create().await?;
            }
            None => self.create().await?,
        }
        let deadline = tokio::time::Instant::now() + self.wait;
        while tokio::time::Instant::now() < deadline {
            if self.answers().await {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        Err(format!(
            "the edge's admin API did not answer within {} s",
            self.wait.as_secs()
        ))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex, PoisonError};
    use std::time::Duration;

    use async_trait::async_trait;
    use ever_one_edge_caddy::Admin;
    use serde_json::Value;

    use super::{CaddyStart, Config, GROUP_LABEL, LABEL, NAME};
    use crate::edge::Start as _;
    use crate::engine::{Engine as _, FakeEngine};

    /// An admin API that answers once the engine runs the container.
    struct Answers {
        engine: Arc<FakeEngine>,
        asked: Mutex<u32>,
    }

    #[async_trait]
    impl Admin for Answers {
        async fn call(
            &self,
            _method: &str,
            _path: &str,
            _body: Option<&Value>,
        ) -> Result<(u16, String), String> {
            *self.asked.lock().unwrap_or_else(PoisonError::into_inner) += 1;
            let running = self.engine.containers().await.unwrap().iter().any(|c| {
                c.name == NAME
                    && c.state == "running"
                    && c.labels.get(LABEL).map(String::as_str) == Some("caddy")
            });
            if running {
                Ok((200, "{}".into()))
            } else {
                Err("connection refused".into())
            }
        }
    }

    fn config() -> Config {
        let dir = std::env::temp_dir().join(format!("edge-start-{}", ulid::Ulid::new()));
        let mut c = Config::on_node(Some(&dir));
        c.run_dir = dir.join("run");
        c
    }

    /// The container: host network, `NET_BIND_SERVICE` its one capability, labelled for the edge
    /// and not for the workloads, the admin API on the socket from the bootstrap, the directories
    /// bound.
    #[tokio::test]
    async fn caddy_starts_on_the_host_network_with_its_socket() {
        let engine = Arc::new(FakeEngine::new());
        let admin = Arc::new(Answers {
            engine: engine.clone(),
            asked: Mutex::new(0),
        });
        let config = config();
        let start = CaddyStart::new(engine.clone(), admin.clone(), config.clone())
            .waiting(Duration::from_secs(2));
        start.start().await.unwrap();
        let spec = engine.spec(NAME).unwrap();
        assert_eq!(spec.network, "host");
        assert_eq!(spec.runtime.cap_add, vec!["NET_BIND_SERVICE"]);
        assert_eq!(spec.labels.get(LABEL).map(String::as_str), Some("caddy"));
        assert!(!spec.labels.contains_key("ever.managed"));
        assert_eq!(
            spec.args,
            vec!["run", "--config", "/run/ever-edge/bootstrap.json"]
        );
        let bootstrap: Value =
            serde_json::from_slice(&std::fs::read(config.run_dir.join("bootstrap.json")).unwrap())
                .unwrap();
        assert_eq!(
            bootstrap["admin"]["listen"],
            "unix//run/ever-edge/admin.sock"
        );
        assert_eq!(spec.mounts[0].target, "/run/ever-edge");
        assert_eq!(spec.mounts[1].target, "/data");

        let _ = engine.take_calls();
        start.start().await.unwrap();
        assert!(
            engine.take_calls().is_empty(),
            "a running edge is left alone"
        );
        let _ = std::fs::remove_dir_all(config.run_dir.parent().unwrap());
    }

    /// With the edge's group (spec 088 decision 8) Caddy runs as root with that group, named in a
    /// label; an edge that is down and was made without it, or with another, is made again.
    #[tokio::test]
    async fn caddy_runs_with_the_edge_group_and_is_made_again_for_another() {
        let engine = Arc::new(FakeEngine::new());
        let admin = Arc::new(Answers {
            engine: engine.clone(),
            asked: Mutex::new(0),
        });
        let config = config();
        let start = CaddyStart::new(engine.clone(), admin.clone(), config.clone())
            .waiting(Duration::from_secs(2));
        start.start().await.unwrap();
        assert_eq!(engine.spec(NAME).unwrap().user, None);
        for gid in [990, 991] {
            engine.exit(NAME, 0);
            let _ = engine.take_calls();
            let grouped = config.clone().with_edge_group(Some(gid));
            CaddyStart::new(engine.clone(), admin.clone(), grouped)
                .waiting(Duration::from_secs(2))
                .start()
                .await
                .unwrap();
            let calls = engine.take_calls();
            assert!(calls.iter().any(|c| c.starts_with("remove")), "{calls:?}");
            let spec = engine.spec(NAME).unwrap();
            assert_eq!(spec.user.as_deref(), Some(format!("0:{gid}").as_str()));
            assert_eq!(spec.labels.get(GROUP_LABEL), Some(&gid.to_string()));
        }
        // The same group again: started as it is.
        engine.exit(NAME, 0);
        let _ = engine.take_calls();
        CaddyStart::new(
            engine.clone(),
            admin,
            config.clone().with_edge_group(Some(991)),
        )
        .waiting(Duration::from_secs(2))
        .start()
        .await
        .unwrap();
        let calls = engine.take_calls();
        assert!(!calls.iter().any(|c| c.starts_with("remove")), "{calls:?}");
        let _ = std::fs::remove_dir_all(config.run_dir.parent().unwrap());
    }

    /// A container of the name that the agent did not create is never replaced.
    #[tokio::test]
    async fn a_foreign_container_of_the_name_is_left_alone() {
        let engine = Arc::new(FakeEngine::new());
        engine.add_foreign(NAME, &[]);
        let admin = Arc::new(Answers {
            engine: engine.clone(),
            asked: Mutex::new(0),
        });
        let start = CaddyStart::new(engine.clone(), admin, config());
        let refused = start.start().await.unwrap_err();
        assert!(refused.contains("did not create"), "{refused}");
    }
}
