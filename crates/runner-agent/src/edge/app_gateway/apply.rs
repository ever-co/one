//! `app_gateway.apply` on a node (spec 088 / H67): run the gateway One asks for, with the image it
//! names, through the switch of decision 11.
//!
//! Before the switch the agent leaves the gateway's `config/` as the program reads it:
//!
//! - `pin.json` (root, 0444): the pin of the first apply. Once a generation has served, a later
//!   apply with another pin is refused (`conflict`): a new policy key comes in a document, signed by
//!   the key before. Until then (no [`GATEWAY`] and no [`WANTED`] yet, nor a `wanted.unread` set
//!   aside) another pin replaces it, so a first apply that never served cannot fix a wrong pin for
//!   good.
//! - `keys` (the gateway's user's, 0400): one sealing key, made here at the first apply. It never
//!   leaves the node and never stands in a payload, an answer or a log.
//! - [`WANTED`] (root, 0600): what One asked for last, read again when the agent starts. It holds the
//!   image and the gateway's config, the pin included, which is public, and nothing of the keys.
//! - [`GATEWAY`] (root, 0600): the id of the gateway this node runs, so another is refused even
//!   when [`WANTED`] cannot be read.
//!
//! [`GATEWAY`] and [`WANTED`] are written and synced under other names before a switch and take
//! their places after it, the folder synced too. To put another gateway on the node, an operator
//! removes the gateway first, then `config/` (the pin, [`GATEWAY`], [`WANTED`] and any
//! `wanted.unread`): while one of them is left, another gateway or pin is refused.
//!
//! The link's socket ([`super::relay`]) listens once the gateway's user is known, before the first
//! generation starts.
//!
//! **Its networks**. The gateway's apps are the processes its routes lead to ([`Routes`]).
//! For each environment network with such processes, the gateway and their containers alone are on
//! the environment's internal network ([`super::internal_network`]), never on the environment's
//! own: a new generation joins them before it starts, and [`GatewayNode::rejoin`] brings them and
//! their members to the routes after each `edge.apply` or `apply` and every [`REJOIN_EVERY`]
//! ([`GatewayNode::rejoin_until`]). `privateNetwork` says whether no way into the processes of
//! those environment networks skips the gateway: a port of the host published there, a layer-4
//! route or an HTTP route of another gate to one of them makes it false. It is reported, never
//! refused.

use std::io::Write as _;
use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ever_one_node_proto::command::{Command, ErrorCode, Outcome};
use ever_one_node_proto::gateway::{
    GatewayApplied, GatewayApply, GatewayCheck, GatewayInspection, GatewayLooked, GatewayPin,
    GatewayPlacement, GatewayScope, GatewayServing,
};
use ring::rand::{SecureRandom as _, SystemRandom};
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;
use zeroize::Zeroizing;

use super::relay::{self, Relay};
use super::{Accounts, AppGateway, Config, Front, Identity, LINK_FOLDER, LINK_SOCKET, Linked};
use crate::edge::Ways;
use crate::engine::Engine;
use crate::link::CommandHandler;

/// What One asked for last, in the gateway's `config/`.
pub const WANTED: &str = "wanted.json";
/// The pin, in the gateway's `config/`.
pub const PIN: &str = "pin.json";

/// The gateway this node runs (its id, one line), kept with what One asked for: another gateway is
/// refused even when `wanted.json` was lost.
pub const GATEWAY: &str = "gateway";
/// The sealing keys, in the gateway's `config/`.
pub const KEYS: &str = "keys";
/// The name of the sealing key made at the first apply.
const FIRST_KEY: &str = "node-1";
/// After the agent starts, the first wait before the gateway is tried again; it doubles from there.
pub const RESUME_FIRST: Duration = Duration::from_secs(15);
/// The longest wait between two tries.
pub const RESUME_MOST: Duration = Duration::from_mins(5);
/// How often the gateway that serves follows its networks on its own (the workloads' reconcile's
/// period), besides after each apply.
pub const REJOIN_EVERY: Duration = crate::workloads::RECONCILE_EVERY;

/// The node's routes as the gateway needs them: the edge's and the workloads'.
#[async_trait]
pub trait Routes: Send + Sync {
    /// Exact match and readiness of the two private routes. An implementation without
    /// a way to confirm them never approves installation.
    async fn inspect(&self, _scopes: &[GatewayScope; 2]) -> ([GatewayPlacement; 2], bool) {
        ([GatewayPlacement::Conflict; 2], false)
    }

    /// The processes of what One sent, by the way a request takes to them.
    async fn ways(&self) -> Ways;
    /// The networks of the processes an upstream names, each once: none when no workload runs it,
    /// several for a key without its environment that more than one environment runs.
    async fn networks_of(&self, process: &str) -> Vec<String>;
    /// The names of the containers of that process on `network`: only that environment's.
    ///
    /// # Errors
    /// The engine does not answer: the networks stay as they are rather than lose their apps.
    async fn containers_of(&self, process: &str, network: &str) -> Result<Vec<String>, String>;
}

/// Where the gateway's apps are.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Reach {
    /// The environment networks of the processes the gateway's routes lead to, of One's.
    pub networks: Vec<String>,
    /// The containers of those processes, by environment network.
    pub gated: super::Gated,
    /// No way into those networks' processes skips the gateway.
    pub private: bool,
}

/// Why an apply did not run: an error code of the node protocol and what a person reads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refused {
    /// The code ([`ErrorCode`]'s constants).
    pub code: &'static str,
    /// Why.
    pub message: String,
}

fn refused(code: &'static str, message: impl Into<String>) -> Refused {
    Refused {
        code,
        message: message.into(),
    }
}

fn failed(message: impl Into<String>) -> Refused {
    refused(ErrorCode::FAILED, message)
}

/// The node's gateway as One asks for it.
pub struct GatewayNode {
    engine: Arc<dyn Engine>,
    front: Arc<dyn Front>,
    routes: Arc<dyn Routes>,
    /// The gateway's config without its image, identity and link: the node's folders and accounts.
    base: Config,
    relay: Arc<Relay>,
    timing: Option<(Duration, Duration, Duration)>,
    cancel: CancellationToken,
    /// One apply at a time; the gateway that runs.
    current: Mutex<Option<Arc<AppGateway>>>,
    /// Whether the link's socket listens.
    listening: Mutex<bool>,
    /// An apply of One's served since the agent started: the resume stops trying.
    asked: AtomicBool,
    /// Wakes the resume when that happens.
    applied: tokio::sync::Notify,
    /// The resume's tries so far.
    tries: AtomicU64,
    /// The resume's first and longest waits.
    waits: (Duration, Duration),
    /// What serves, for `app_gateway.look`.
    serving: std::sync::Mutex<Option<GatewayServing>>,
    /// Wakes [`Self::rejoin_until`]: the routes may have changed.
    changed: Arc<tokio::sync::Notify>,
}

impl GatewayNode {
    /// The gateway of this node: `base` names its folders (its image and identity come with each
    /// apply), `one` is One's address, whose origin the gateway signs for, and `routes` say where
    /// its apps are.
    ///
    /// # Errors
    /// `one` has no origin.
    pub fn new(
        engine: Arc<dyn Engine>,
        front: Arc<dyn Front>,
        routes: Arc<dyn Routes>,
        base: Config,
        one: &str,
        cancel: CancellationToken,
    ) -> Result<Self, String> {
        let origin = url::Url::parse(one)
            .map_err(|e| format!("One's address: {e}"))?
            .origin()
            .ascii_serialization();
        Ok(Self {
            engine,
            front,
            routes,
            base,
            relay: Arc::new(Relay::new(&origin)?),
            timing: None,
            cancel,
            current: Mutex::new(None),
            listening: Mutex::new(false),
            asked: AtomicBool::new(false),
            applied: tokio::sync::Notify::new(),
            tries: AtomicU64::new(0),
            waits: (RESUME_FIRST, RESUME_MOST),
            serving: std::sync::Mutex::new(None),
            changed: Arc::new(tokio::sync::Notify::new()),
        })
    }

    /// What wakes the gateway's networks after an apply of the edge or the workloads.
    #[must_use]
    pub fn changed(&self) -> Arc<tokio::sync::Notify> {
        self.changed.clone()
    }

    /// Other waits for the resume (tests).
    #[must_use]
    pub const fn resume_waits(mut self, first: Duration, most: Duration) -> Self {
        self.waits = (first, most);
        self
    }

    /// How many times the resume has tried.
    #[cfg(test)]
    pub(crate) fn resume_tries(&self) -> u64 {
        self.tries.load(Ordering::SeqCst)
    }

    /// Other waits for the switch (tests).
    #[must_use]
    pub const fn timing(mut self, ready: Duration, settle: Duration, grace: Duration) -> Self {
        self.timing = Some((ready, settle, grace));
        self
    }

    fn config_dir(&self) -> PathBuf {
        self.base.state_dir.join("config")
    }

    /// The gateway of `wanted`, on `networks`.
    fn gateway(&self, wanted: &GatewayApply, digest: &str, networks: &[String]) -> AppGateway {
        let mut config = self.base.clone();
        config.join = networks.to_vec();
        config.image.clone_from(&wanted.digest);
        config.identity = Identity {
            gateway: wanted.config.gateway.clone(),
            workspace: wanted.config.workspace.clone(),
            home: wanted.config.home.clone(),
        };
        config.link = Some(Linked {
            audience: self.relay.audience().to_owned(),
            digest: digest.to_owned(),
        });
        let gateway = AppGateway::new(self.engine.clone(), self.front.clone(), config);
        if let Some((ready, settle, grace)) = self.timing {
            gateway.timing(ready, settle, grace)
        } else {
            gateway
        }
    }

    /// Runs `wanted`: the same as what serves answers the generation that serves, anything else
    /// starts the next one and hands it the requests.
    ///
    /// # Errors
    /// [`Refused`]: the payload (`invalid`), another pin or another gateway (`conflict`), or the
    /// node and the switch (`failed`, the one before keeps serving).
    pub async fn apply(&self, wanted: &GatewayApply) -> Result<GatewayApplied, Refused> {
        let mut current = self.current.lock().await;
        let applied = self.run(&mut current, wanted).await?;
        // Only an apply that served ends the resume's tries (a failed one leaves `wanted.json` as
        // it was, so the resume goes on bringing back what served last). Set under the lock, so
        // that no try of the resume comes after it unseen.
        self.asked.store(true, Ordering::Release);
        drop(current);
        self.applied.notify_one();
        Ok(applied)
    }

    /// [`Self::apply`]'s work, under its lock (`current`).
    async fn run(
        &self,
        current: &mut Option<Arc<AppGateway>>,
        wanted: &GatewayApply,
    ) -> Result<GatewayApplied, Refused> {
        if let Some(why) = wanted.refusal() {
            return Err(refused(ErrorCode::INVALID, why));
        }
        let digest = wanted
            .image_digest()
            .ok_or_else(|| refused(ErrorCode::INVALID, "`digest` names no digest"))?;
        let kept = self.config_dir().join(WANTED);
        let gateway_file = self.config_dir().join(GATEWAY);
        let before = read_wanted(&kept)?;
        let runs = match &before {
            Some(before) => Some(before.config.gateway.clone()),
            None => read_gateway(&gateway_file)?,
        };
        if let Some(runs) = &runs
            && *runs != wanted.config.gateway
        {
            return Err(refused(
                ErrorCode::CONFLICT,
                format!("this node runs the gateway {runs}; it goes before another comes"),
            ));
        }
        let reach = self.reach().await.map_err(failed)?;
        let gateway = Arc::new(self.gateway(wanted, digest, &reach.networks));
        let accounts = gateway.ready_to_serve().await.map_err(failed)?;
        // The pin is fixed once a generation has served (the gateway's id and `wanted.json` take
        // their places after it, and one set aside unread was written so too).
        keep_pin(
            &self.config_dir().join(PIN),
            &wanted.config.pin,
            runs.is_some() || kept.with_extension("unread").exists(),
        )?;
        keep_keys(&self.config_dir().join(KEYS), accounts)?;
        self.listen(accounts).await?;
        let resumed = if before.as_ref() == Some(wanted) {
            gateway.resume().await.map_err(failed)?
        } else {
            None
        };
        // What One asked for is written before a switch: a node that
        // cannot write it fails the apply while the generation before still serves, and after
        // the switch only the renames are left.
        let wanted_bytes = serde_json::to_vec(wanted).unwrap_or_default();
        let staged = match resumed {
            Some(_) => None,
            None => Some(
                Staged::write(&[
                    (
                        gateway_file.as_path(),
                        wanted.config.gateway.as_bytes(),
                        0o600,
                    ),
                    (kept.as_path(), wanted_bytes.as_slice(), 0o600),
                ])
                .map_err(failed)?,
            ),
        };
        let generation = match resumed {
            Some(generation) => generation,
            None => match gateway.switch().await {
                Ok(generation) => generation,
                Err(e) => {
                    if let Some(staged) = staged {
                        staged.discard();
                    }
                    return Err(failed(e));
                }
            },
        };
        // From here this generation serves: the node's state says so before anything else can
        // fail, and what fails after it is a warning, not a failed apply (the re-join comes again
        // after every change and every REJOIN_EVERY).
        *current = Some(Arc::clone(&gateway));
        *self
            .serving
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(GatewayServing {
            generation,
            digest: wanted.digest.clone(),
        });
        let mut warnings = Vec::new();
        // A rename in its own directory needs no room; should one fail even so, One's next
        // apply writes both again.
        if let Some(staged) = staged
            && let Err(e) = staged.commit()
        {
            warnings.push(e);
        }
        // A node whose agent kept no gateway's id beside `wanted.json` yet keeps it now.
        if resumed.is_some()
            && !gateway_file.exists()
            && let Err(e) = write_new(&gateway_file, wanted.config.gateway.as_bytes(), 0o600, None)
        {
            warnings.push(format!("{GATEWAY}: {e}"));
        }
        // The apps on the internal networks with the one that serves; those of apps gone, gone.
        if let Err(e) = gateway.rejoin(&reach.gated).await {
            warnings.push(format!("the apps' networks: {e}"));
        }
        let warning = (!warnings.is_empty()).then(|| warnings.join("; "));
        if let Some(warning) = &warning {
            tracing::warn!(%warning, generation, "app gateway: it serves, but not all is as it must be yet");
        }
        Ok(GatewayApplied {
            generation,
            serving: wanted.digest.clone(),
            private_network: reach.private,
            networks: reach.networks,
            warning,
        })
    }

    /// Where the gateway's apps are now ([`Routes`] and the engine's networks).
    ///
    /// # Errors
    /// The engine does not answer, here or for the containers of an app: then nothing is known,
    /// and [`Self::rejoin`] leaves the networks as they are.
    pub async fn reach(&self) -> Result<Reach, String> {
        let ways = self.routes.ways().await;
        let ours: std::collections::BTreeSet<String> = self
            .engine
            .networks()
            .await
            .map_err(|e| e.to_string())?
            .into_iter()
            .filter(|n| crate::workloads::managed(&n.labels))
            .map(|n| n.name)
            .collect();
        let mut gated = super::Gated::new();
        for process in &ways.gated {
            let found = self.routes.networks_of(process).await;
            let network = match found.as_slice() {
                [network] => network,
                [] => continue,
                several => {
                    // A key without its environment that several environments run: which one's
                    // apps it opens is not known, so none joins for it (decision 5 keeps the
                    // environments apart).
                    tracing::warn!(
                        process = %process,
                        networks = ?several,
                        "app gateway: an upstream names a process of several environments; none of them joins for it"
                    );
                    continue;
                }
            };
            if ours.contains(network) {
                let containers = self.routes.containers_of(process, network).await?;
                gated.entry(network.clone()).or_default().extend(containers);
            }
        }
        let networks: std::collections::BTreeSet<String> = gated.keys().cloned().collect();
        let mut private = true;
        for process in &ways.past {
            let found = self.routes.networks_of(process).await;
            if found.iter().any(|network| networks.contains(network)) {
                private = false;
            }
        }
        for network in &networks {
            let members = self
                .engine
                .members(network)
                .await
                .map_err(|e| e.to_string())?;
            if members.iter().any(|m| m.published) {
                private = false;
            }
        }
        Ok(Reach {
            networks: networks.into_iter().collect(),
            gated,
            private,
        })
    }

    /// The gateway that serves on the networks of [`Self::reach`]; nothing while none serves.
    /// Under the apply's lock, so never halfway through a switch.
    ///
    /// # Errors
    /// The engine does not answer, or refuses a network.
    pub async fn rejoin(&self) -> Result<(), String> {
        let current = self.current.lock().await;
        let Some(gateway) = current.as_ref() else {
            return Ok(());
        };
        let reach = self.reach().await?;
        gateway.rejoin(&reach.gated).await
    }

    /// [`Self::rejoin`] after each [`Self::changed`] and every [`REJOIN_EVERY`], until `cancel`.
    pub async fn rejoin_until(&self, cancel: &CancellationToken) {
        loop {
            tokio::select! {
                () = cancel.cancelled() => return,
                () = self.changed.notified() => {}
                () = tokio::time::sleep(REJOIN_EVERY) => {}
            }
            if let Err(error) = self.rejoin().await {
                tracing::warn!(%error, "app gateway: its networks are not as they must be");
            }
        }
    }

    /// What `app_gateway.look` answers: what serves (none once its container stopped or went) and
    /// where its apps are. It changes nothing.
    ///
    /// # Errors
    /// The engine does not answer.
    pub async fn look(&self) -> Result<GatewayLooked, String> {
        let reach = self.reach().await?;
        let kept = self
            .serving
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let mut serving = None;
        if let Some(kept) = kept {
            let name = format!("{}-{}", self.base.name, kept.generation);
            let containers = self.engine.containers().await.map_err(|e| e.to_string())?;
            if containers
                .iter()
                .any(|c| c.name == name && c.state == "running")
            {
                serving = Some(kept);
            }
        }
        Ok(GatewayLooked {
            serving,
            private_network: reach.private,
            networks: reach.networks,
        })
    }

    /// Check the kept image, identity and pin under the switch lock, then the live
    /// scopes and networks. A damaged or partial install is never an empty node.
    async fn inspect(&self, check: &GatewayCheck) -> Result<GatewayInspection, Refused> {
        if let Some(why) = check.gateway.refusal() {
            return Err(refused(ErrorCode::INVALID, why));
        }
        let _current = self.current.lock().await;
        let file = self.config_dir().join(WANTED);
        let mut status = self.look().await.map_err(failed)?;
        // The apply path repairs damaged files. A read must never move or repair one.
        let id = read_gateway(&self.config_dir().join(GATEWAY))?;
        let kept = match std::fs::read(&file) {
            Ok(bytes)
                if id.as_ref() == Some(&check.gateway.config.gateway)
                    && serde_json::from_slice::<GatewayApply>(&bytes).as_ref().ok()
                        == Some(&check.gateway)
                    && std::fs::read(self.config_dir().join(PIN))
                        .ok()
                        .and_then(|b| serde_json::from_slice::<GatewayPin>(&b).ok())
                        .as_ref()
                        == Some(&check.gateway.config.pin) =>
            {
                GatewayPlacement::Bound
            }
            Err(e)
                if e.kind() == std::io::ErrorKind::NotFound
                    && status.serving.is_none()
                    && !file
                        .with_extension("unread")
                        .try_exists()
                        .map_err(|_| failed("cannot check gateway state"))?
                    && id.is_none() =>
            {
                GatewayPlacement::Vacant
            }
            _ => GatewayPlacement::Conflict,
        };
        // A running orphan cannot be claimed as a new installation. A matching
        // name alone is insufficient to identify a live generation.
        let containers = self
            .engine
            .containers()
            .await
            .map_err(|_| failed("cannot identify the running gateway"))?;
        let prefix = format!("{}-", self.base.name);
        let live = containers
            .iter()
            .filter(|c| c.state == "running" && c.name.starts_with(&prefix));
        let gateway = match &status.serving {
            Some(serving)
                if live.clone().any(|c| {
                    c.name == format!("{prefix}{}", serving.generation)
                        && c.labels
                            .get(super::LABEL)
                            .is_some_and(|kind| kind == super::KIND)
                        && c.labels.get(super::IMAGE) == Some(&check.gateway.digest)
                        && c.labels.get(super::GENERATION) == Some(&serving.generation.to_string())
                }) =>
            {
                kept
            }
            None if live.count() == 0 => kept,
            _ => GatewayPlacement::Conflict,
        };
        let (routes, ready) = self.routes.inspect(&check.routes).await;
        let joined = self.checked_network(&check.network, &mut status).await?;
        Ok(GatewayInspection {
            status,
            gateway,
            routes,
            ready: ready && joined,
        })
    }

    /// Before first install, check the prospective environment too. Once ready,
    /// each gated process and only those processes must have joined the serving
    /// generation on the agent's internal network. Never infer that from desire.
    pub(super) async fn checked_network(
        &self,
        name: &str,
        status: &mut GatewayLooked,
    ) -> Result<bool, Refused> {
        if !name.starts_with("ever-")
            || name.len() > 255
            || !name
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_' | b'.'))
        {
            return Err(refused(ErrorCode::INVALID, "invalid private network name"));
        }
        let unavailable = |_| failed("cannot verify the private environment network");
        let networks = self.engine.networks().await.map_err(unavailable)?;
        let Some(environment) = networks.iter().find(|n| n.name == name) else {
            return Ok(false);
        };
        let reach = self.reach().await.map_err(failed)?;
        status.private_network &= reach.private;
        let mut expected = reach.gated.get(name).cloned().unwrap_or_default();
        let members = self
            .engine
            .members(&environment.id)
            .await
            .map_err(unavailable)?;
        if !crate::workloads::managed(&environment.labels)
            || members
                .iter()
                .any(|m| m.published || !expected.contains(&m.name))
        {
            status.private_network = false;
            return Ok(false);
        }
        let Some(serving) = &status.serving else {
            return Ok(false);
        };
        if expected.is_empty() || members.len() != expected.len() {
            return Ok(false);
        }
        expected.insert(format!("{}-{}", self.base.name, serving.generation));
        let internal = super::internal_network(name);
        let Some(gate) = networks.iter().find(|n| n.name == internal) else {
            return Ok(false);
        };
        let joined = self.engine.members(&gate.id).await.map_err(unavailable)?;
        Ok(gate.internal
            && gate
                .labels
                .get(super::SERVES_LABEL)
                .is_some_and(|s| s == name)
            && gate
                .labels
                .get(super::LABEL)
                .is_some_and(|s| s == super::KIND)
            && joined.len() == expected.len()
            && joined
                .iter()
                .all(|m| !m.published && expected.contains(&m.name)))
    }

    /// After the agent starts: the gateway One asked for last serves again (the newest that
    /// listens), or starts when none runs. Says its generation; none when One never asked, or
    /// when an apply of One's has served since the agent started (it is One's from there).
    ///
    /// # Errors
    /// The node is not ready for it yet (the edge does not run), or the switch failed.
    pub async fn resume(&self) -> Result<Option<u64>, String> {
        let mut current = self.current.lock().await;
        if self.asked.load(Ordering::Acquire) {
            return Ok(None);
        }
        let Some(wanted) = read_wanted(&self.config_dir().join(WANTED)).map_err(|r| r.message)?
        else {
            return Ok(None);
        };
        self.run(&mut current, &wanted)
            .await
            .map(|applied| Some(applied.generation))
            .map_err(|r| r.message)
    }

    /// After the agent starts: [`Self::resume`] until the gateway serves, an apply of One's
    /// serves, or `cancel`. The waits between tries start at [`RESUME_FIRST`] and double up to
    /// [`RESUME_MOST`], so a node whose edge comes up late (a slow pull after a reboot) serves
    /// again once it does, without waiting for One. An apply that fails does not end the tries.
    /// Says the generation when the resume brought it back; none when there was nothing to bring
    /// back, an apply served instead, or `cancel`.
    pub async fn resume_until_served(&self, cancel: &CancellationToken) -> Option<u64> {
        let (mut wait, most) = self.waits;
        loop {
            let tried = self.resume().await;
            self.tries.fetch_add(1, Ordering::SeqCst);
            match tried {
                Ok(Some(generation)) => {
                    tracing::info!(generation, "app gateway: it serves again");
                    return Some(generation);
                }
                Ok(None) => return None,
                Err(error) => {
                    tracing::info!(%error, ?wait, "app gateway: it does not serve again yet");
                }
            }
            tokio::select! {
                () = cancel.cancelled() => return None,
                () = self.applied.notified() => {}
                () = tokio::time::sleep(wait) => {}
            }
            wait = wait.saturating_mul(2).min(most);
        }
    }

    /// The link's socket listens, once.
    async fn listen(&self, accounts: Accounts) -> Result<(), Refused> {
        let mut listening = self.listening.lock().await;
        if *listening {
            return Ok(());
        }
        let path = self.base.state_dir.join(LINK_FOLDER).join(LINK_SOCKET);
        let listener = relay::bind(&path, accounts.gateway_uid)
            .map_err(|e| failed(format!("the link's socket {}: {e}", path.display())))?;
        tokio::spawn(relay::serve(
            listener,
            self.relay.clone(),
            self.cancel.clone(),
        ));
        *listening = true;
        Ok(())
    }
}

/// What One asked for last; none before the first apply. A file that cannot be read as one counts
/// as none: it is set aside beside it (`.unread`) and named in the log, so that One's next apply
/// mends it instead of failing for ever.
fn read_wanted(path: &Path) -> Result<Option<GatewayApply>, Refused> {
    match std::fs::read(path) {
        Ok(bytes) => match serde_json::from_slice(&bytes) {
            Ok(wanted) => Ok(Some(wanted)),
            Err(e) => {
                let aside = path.with_extension("unread");
                let moved = std::fs::rename(path, &aside);
                tracing::warn!(
                    file = %path.display(),
                    error = %e,
                    set_aside = moved.is_ok(),
                    "app gateway: what One asked for last cannot be read; it counts as nothing asked"
                );
                moved.map_err(|e| failed(format!("{}: {e}", path.display())))?;
                Ok(None)
            }
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(failed(format!("{}: {e}", path.display()))),
    }
}

/// The gateway this node runs, kept beside what One asked for; none before the first apply.
fn read_gateway(path: &Path) -> Result<Option<String>, Refused> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(text.trim().to_owned()).filter(|id| !id.is_empty())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(failed(format!("{GATEWAY}: {e}"))),
    }
}

/// Files written beside their places, each under another name, and renamed into them together
/// once what they say is so.
struct Staged(Vec<(std::path::PathBuf, std::path::PathBuf)>);

impl Staged {
    /// Writes each `(path, bytes, mode)` beside its path (the agent's own). The error names the
    /// file.
    fn write(files: &[(&Path, &[u8], u32)]) -> Result<Self, String> {
        let mut staged = Self(Vec::new());
        for (path, bytes, mode) in files {
            match stage(path, bytes, *mode, None) {
                Ok(next) => staged.0.push((next, path.to_path_buf())),
                Err(e) => {
                    staged.discard();
                    return Err(format!("{}: {e}", named(path)));
                }
            }
        }
        Ok(staged)
    }

    /// Each file takes its place, in order, and the directory is synced, so the renames outlast
    /// a power loss. The error names the file.
    fn commit(self) -> Result<(), String> {
        for (next, path) in &self.0 {
            std::fs::rename(next, path).map_err(|e| format!("{}: {e}", named(path)))?;
        }
        for (_, path) in &self.0 {
            sync_parent(path).map_err(|e| format!("{}: {e}", named(path)))?;
        }
        Ok(())
    }

    /// The files go, and nothing changed.
    fn discard(self) {
        for (next, _) in &self.0 {
            let _ = std::fs::remove_file(next);
        }
    }
}

/// The pin of the first apply, kept. Once `fixed` (a generation has served), another is refused;
/// before, another replaces it.
fn keep_pin(path: &Path, pin: &GatewayPin, fixed: bool) -> Result<(), Refused> {
    let write = || {
        let text = serde_json::to_vec(pin).unwrap_or_default();
        write_new(path, &text, 0o444, None).map_err(|e| failed(format!("{PIN}: {e}")))
    };
    match std::fs::read(path) {
        Ok(bytes) => {
            let kept: Option<GatewayPin> = serde_json::from_slice(&bytes).ok();
            if kept.as_ref() == Some(pin) {
                Ok(())
            } else if fixed {
                Err(refused(
                    ErrorCode::CONFLICT,
                    "the gateway keeps the pin it has served with; a new policy key comes in a \
                     document signed by the key before",
                ))
            } else {
                write()
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => write(),
        Err(e) => Err(failed(format!("{PIN}: {e}"))),
    }
}

/// A sealing key for the gateway, made here when it has none. One kept from before is the
/// gateway's alone (0400, its user and the edge's group): a file left wider or owned otherwise by
/// an earlier install is narrowed first, and anything but a plain file is refused.
fn keep_keys(path: &Path, accounts: Accounts) -> Result<(), Refused> {
    use std::os::unix::fs::MetadataExt as _;
    let said = |e: std::io::Error| failed(format!("{KEYS}: {e}"));
    match std::fs::symlink_metadata(path) {
        Ok(meta) if !meta.file_type().is_file() => {
            return Err(failed(format!("{KEYS} is not a plain file")));
        }
        Ok(meta) => {
            let owner = (accounts.gateway_uid, accounts.edge_gid);
            if meta.mode() & 0o7777 != 0o400 || (meta.uid(), meta.gid()) != owner {
                std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o400))
                    .map_err(said)?;
                std::os::unix::fs::chown(path, Some(owner.0), Some(owner.1)).map_err(said)?;
                tracing::warn!("app gateway: its keys were not the gateway's alone; now they are");
            }
            return Ok(());
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(said(e)),
    }
    let mut bytes = Zeroizing::new([0_u8; 32]);
    SystemRandom::new()
        .fill(&mut bytes[..])
        .map_err(|_| failed("this node gives no random numbers"))?;
    // Room for the whole line up front, so that no copy of the key is left behind as it grows.
    let mut line = Zeroizing::new(String::with_capacity(64));
    line.push_str(FIRST_KEY);
    line.push(' ');
    URL_SAFE_NO_PAD.encode_string(&bytes[..], &mut line);
    line.push('\n');
    let owner = Some((accounts.gateway_uid, accounts.edge_gid));
    write_new(path, line.as_bytes(), 0o400, owner).map_err(|e| failed(format!("{KEYS}: {e}")))
}

/// Writes `bytes` to `path` through a file beside it, made with `mode` (and `owner`), so that no
/// one sees it half written or with a wider mode.
fn write_new(
    path: &Path,
    bytes: &[u8],
    mode: u32,
    owner: Option<(u32, u32)>,
) -> std::io::Result<()> {
    let next = stage(path, bytes, mode, owner)?;
    std::fs::rename(&next, path)?;
    sync_parent(path)
}

/// The directory of `path` synced, so that a rename in it outlasts a power loss.
fn sync_parent(path: &Path) -> std::io::Result<()> {
    match path.parent() {
        Some(folder) => std::fs::File::open(folder)?.sync_all(),
        None => Ok(()),
    }
}

/// The name of `path` in its folder, for a message.
fn named(path: &Path) -> String {
    path.file_name().map_or_else(
        || path.display().to_string(),
        |name| name.to_string_lossy().into_owned(),
    )
}

/// Writes `bytes` beside `path` (`<path>.next`), made with `mode` (and `owner`) and synced; says
/// where.
fn stage(
    path: &Path,
    bytes: &[u8],
    mode: u32,
    owner: Option<(u32, u32)>,
) -> std::io::Result<std::path::PathBuf> {
    let next = path.with_extension("next");
    let _ = std::fs::remove_file(&next);
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode)
        .open(&next)?;
    // The mode as asked, whatever the agent's umask.
    file.set_permissions(std::fs::Permissions::from_mode(mode))?;
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);
    if let Some((uid, gid)) = owner {
        std::os::unix::fs::chown(&next, Some(uid), Some(gid))?;
    }
    Ok(next)
}

/// `app_gateway.apply`.
pub struct GatewayApplyCommand(pub Arc<GatewayNode>);

#[async_trait]
impl CommandHandler for GatewayApplyCommand {
    async fn handle(&self, command: &Command) -> Outcome {
        let Ok(wanted) = serde_json::from_value::<GatewayApply>(command.payload.clone()) else {
            return Outcome::error(
                ErrorCode::INVALID,
                "the payload is `{ digest, config: { gateway, workspace, home, pin } }`",
            );
        };
        match self.0.apply(&wanted).await {
            Ok(applied) => Outcome::Ok {
                value: serde_json::to_value(applied).unwrap_or_default(),
            },
            Err(refusal) => Outcome::error(refusal.code, refusal.message),
        }
    }
}

/// `app_gateway.look`.
pub struct GatewayLookCommand(pub Arc<GatewayNode>);

#[async_trait]
impl CommandHandler for GatewayLookCommand {
    async fn handle(&self, command: &Command) -> Outcome {
        if let Some(value) = command.payload.get("check") {
            let Ok(check) = serde_json::from_value::<GatewayCheck>(value.clone()) else {
                return Outcome::error(ErrorCode::INVALID, "invalid gateway check");
            };
            return match self.0.inspect(&check).await {
                Ok(answer) => Outcome::Ok {
                    value: serde_json::to_value(answer).unwrap_or_default(),
                },
                Err(refusal) => Outcome::error(refusal.code, refusal.message),
            };
        }
        match self.0.look().await {
            Ok(looked) => Outcome::Ok {
                value: serde_json::to_value(looked).unwrap_or_default(),
            },
            Err(error) => Outcome::error(ErrorCode::FAILED, error),
        }
    }
}
