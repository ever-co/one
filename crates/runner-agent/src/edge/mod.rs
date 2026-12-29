//! The node's edge (spec 027 / H06 decisions 1–3): `edge.apply` hands the agent the edge state of
//! the whole node, or of one workload's scope (One sends one workload at a time, as with H05's
//! `apply`), which the agent combines with the others'; the agent resolves each upstream (a process
//! key and a port) to the ready replicas' addresses from its own readiness state and gives the
//! resolved state to the [`EdgeProvider`] (Caddy on a node, [`ever_one_edge_api::fake::FakeEdge`]
//! in tests).
//!
//! - **Readiness gates traffic** (decision 3): [`Edge::refresh`] resolves again on the agent's
//!   schedule and switches a route's upstreams when its ready set changed, without a new state.
//! - **A restarted proxy** gets the served state again ([`EdgeProvider::ensure`]).
//! - **Kept on disk** (`<state>/edge.json`, 0600) without certificate keys, so a rebooted node
//!   serves its routes while One is unreachable; a route whose certificate One holds waits for
//!   One's next `edge.apply` (keys live only in memory and the proxy, decision 10a).
//! - The answer carries each host's certificate status (decision 10): sending the same
//!   generation again is how One reads it.
//! - Access lines come from the proxy over a socket ([`access`]) and leave in log batches; each is
//!   also counted in its traffic minute ([`traffic`], spec 037 / H16).
//! - **Certificates One keeps** (decision 10a): what the proxy obtains is handed to One (the
//!   `edge.certificate` ask) and, before a host the proxy holds nothing for is served, One's kept
//!   certificate is taken into the proxy's own store (`edge.certificates`), so a replaced node
//!   orders nothing again. [`Edge::sync_certificates`] does both every [`CERTIFICATES_EVERY`]; a
//!   renewal on another node reaches this one then.
//! - **The host firewall** lets in exactly the node ports the served state's layer-4 routes
//!   listen on ([`firewall`]): opened after the proxy takes the state, and those the
//!   agent opened closed once no route holds them.

pub mod access;
// A node is a Linux host (spec 088 decision 8).
#[cfg(target_os = "linux")]
pub mod app_gateway;
pub mod container;
pub mod firewall;
pub mod gate;
mod gateway_scopes;
#[cfg(all(test, unix))]
mod sandbox;
pub mod traffic;
pub mod tunnel;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use ever_one_edge_api::kept::{FETCH, Fetch, Fetched, Held, KEEP};
use ever_one_edge_api::{
    Applied, CertificateBundle, EdgeError, EdgeProvider, EdgeSettings, EdgeState,
    IssuedCertificate, Tls, Upstream,
};
use ever_one_node_proto::command::{Command, ErrorCode, Failure, Outcome};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::sync::Mutex;

use crate::link::{AskError, Asker, CommandHandler, TaskContext};

/// Where upstream addresses come from: the node runtime's ready replicas.
#[async_trait]
pub trait Resolve: Send + Sync {
    /// The `ip:port` of each ready replica of the process `key` (`<environment>/<resource>/<process>`
    /// from One, or `<resource>/<process>`).
    async fn addresses(&self, key: &str, port: u16) -> Vec<String>;

    /// Writes `certificate` into the process files it is delivered to (decision 10c). Nothing by
    /// default.
    async fn deliver(&self, certificate: &CertificateBundle) {
        let _ = certificate;
    }
}

#[async_trait]
impl Resolve for crate::workloads::Workloads {
    async fn addresses(&self, key: &str, port: u16) -> Vec<String> {
        Self::addresses(self, key, port).await
    }

    async fn deliver(&self, certificate: &CertificateBundle) {
        Self::deliver(self, certificate).await;
    }
}

/// Starts the proxy before the first state is served (Caddy's container, on a node).
#[async_trait]
pub trait Start: Send + Sync {
    /// Makes the proxy run.
    ///
    /// # Errors
    /// Why it could not start.
    async fn start(&self) -> Result<(), String>;
}

/// The processes of what One sent, by the way a request takes to them (spec 088).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Ways {
    /// Of HTTP routes the node's app gateway decides (`auth: App`).
    pub gated: std::collections::BTreeSet<String>,
    /// Reached past it: by an HTTP route with any other gate, or by a layer-4 route.
    pub past: std::collections::BTreeSet<String>,
}

impl Ways {
    /// The ways of `state`'s routes.
    #[must_use]
    pub fn of(state: &EdgeState) -> Self {
        let mut ways = Self::default();
        for route in &state.http_routes {
            let to = if route.auth.is_app() {
                &mut ways.gated
            } else {
                &mut ways.past
            };
            to.extend(route.upstreams.iter().map(|u| u.process.clone()));
        }
        for route in &state.l4_routes {
            ways.past
                .extend(route.upstreams.iter().map(|u| u.process.clone()));
        }
        ways
    }
}

/// What One sent, per scope (`<environment>/<resource>`, H05's workload scope; `""` for a state
/// sent for the whole node), and the generation of the combined state last served.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Sent {
    scopes: BTreeMap<String, EdgeState>,
    generation: u64,
}

impl Sent {
    /// Every scope's routes and certificates as one state at `generation`, with the settings of
    /// the scope sent last.
    fn combined(&self, generation: u64) -> EdgeState {
        let mut out = EdgeState {
            generation,
            ..EdgeState::default()
        };
        if let Some(newest) = self.scopes.values().max_by_key(|s| s.generation) {
            out.settings = newest.settings.clone();
        }
        for state in self.scopes.values() {
            out.http_routes.extend(state.http_routes.iter().cloned());
            out.l4_routes.extend(state.l4_routes.iter().cloned());
            for c in &state.certificates {
                if !out.certificates.iter().any(|kept| kept.id == c.id) {
                    out.certificates.push(c.clone());
                }
            }
        }
        out
    }

    fn is_empty(&self) -> bool {
        self.scopes
            .values()
            .all(|s| s.http_routes.is_empty() && s.l4_routes.is_empty())
    }
}

/// The edge's driver on the node.
pub struct Edge {
    provider: Arc<dyn EdgeProvider>,
    resolver: Arc<dyn Resolve>,
    start: Option<Arc<dyn Start>>,
    /// `edge.json`, when the node keeps state.
    path: Option<PathBuf>,
    /// What One sent (upstreams unresolved); applies run one at a time under it.
    sent: Mutex<Sent>,
    /// Asks One for the certificates it keeps and hands it those obtained (decision 10a).
    asker: std::sync::OnceLock<Arc<dyn Asker>>,
    /// Certificates obtained that One has not taken yet, per host: handed again on each sync.
    unkept: Mutex<BTreeMap<String, IssuedCertificate>>,
    /// Each served route's `access_log` (spec 037 / H16 decision 21), read for every access line.
    access: std::sync::RwLock<std::collections::HashMap<String, ever_one_edge_api::AccessLog>>,
    /// The host firewall's node ports, when the agent drives one.
    ports: Option<Arc<firewall::Ports>>,
}

/// How often [`Edge::refresh`] runs on a node.
pub const REFRESH_EVERY: std::time::Duration = std::time::Duration::from_secs(2);

/// How often [`Edge::sync_certificates`] runs on a node.
pub const CERTIFICATES_EVERY: std::time::Duration = std::time::Duration::from_secs(60);

/// The modules the node's edge image has beyond the stock Caddy: none until the agent runs the
/// edge's own image, which turns them on here. The provider serves what they allow, and the agent
/// reports them ([`FACT`]) so One sends nothing else.
pub const MODULES: ever_one_edge_caddy::Modules = ever_one_edge_caddy::Modules {
    rate_limit: false,
    layer4: false,
};

/// The `extra` fact under which the agent reports its edge's modules (`{ "modules": [...] }`).
pub const FACT: &str = "edge";

/// The [`FACT`] for `modules`: their names, or nothing when the edge has none.
#[must_use]
pub fn fact(modules: ever_one_edge_caddy::Modules) -> Option<serde_json::Value> {
    let names: Vec<&str> = [
        ("layer4", modules.layer4),
        ("rate_limit", modules.rate_limit),
    ]
    .into_iter()
    .filter_map(|(name, on)| on.then_some(name))
    .collect();
    (!names.is_empty()).then(|| json!({ "modules": names }))
}

/// Facts with the edge's ([`FACT`]) added.
pub struct WithEdge<F> {
    facts: F,
    edge: Option<serde_json::Value>,
}

impl<F> WithEdge<F> {
    /// `facts`, plus `edge` when the edge has modules.
    #[must_use]
    pub const fn new(facts: F, edge: Option<serde_json::Value>) -> Self {
        Self { facts, edge }
    }
}

#[async_trait]
impl<F: crate::facts::FactsSource> crate::facts::FactsSource for WithEdge<F> {
    async fn facts(&self) -> ever_one_node_proto::Facts {
        let mut facts = self.facts.facts().await;
        if let Some(edge) = &self.edge {
            facts.extra.insert(FACT.to_owned(), edge.clone());
        }
        facts
    }
}

/// `state` as the proxy takes it: without the certificates sent only for process files (decision
/// 10c), which no route names: a plugin's private-CA leaf, or a certificate a
/// workload takes into its files on a node that serves none of its hosts, is never loaded into
/// the proxy, where it would answer its host for any route.
fn for_the_proxy(mut state: EdgeState) -> EdgeState {
    let named: Vec<String> = state
        .http_routes
        .iter()
        .filter_map(|r| match &r.tls {
            Tls::Certificate { id } => Some(id.clone()),
            _ => None,
        })
        .collect();
    state
        .certificates
        .retain(|c| c.deliver_to.is_empty() || named.contains(&c.id));
    state
}

/// The hosts of `state` whose certificate the proxy obtains by ACME, sorted, once each.
fn acme_hosts(state: &EdgeState) -> Vec<String> {
    let mut hosts: Vec<String> = state
        .http_routes
        .iter()
        .filter(|r| matches!(r.tls, Tls::Acme))
        .flat_map(|r| r.hosts.iter().cloned())
        .collect();
    hosts.sort();
    hosts.dedup();
    hosts
}

impl Edge {
    /// The edge over `provider`, upstreams from `resolver`, kept under `state_dir`.
    #[must_use]
    pub fn new(
        provider: Arc<dyn EdgeProvider>,
        resolver: Arc<dyn Resolve>,
        state_dir: Option<&Path>,
    ) -> Self {
        Self {
            provider,
            resolver,
            start: None,
            path: state_dir.map(|d| d.join("edge.json")),
            sent: Mutex::new(Sent::default()),
            asker: std::sync::OnceLock::new(),
            unkept: Mutex::new(BTreeMap::new()),
            access: std::sync::RwLock::default(),
            ports: None,
        }
    }

    /// Opens the served state's node ports in the host firewall through `ports`.
    #[must_use]
    pub fn with_ports(mut self, ports: Arc<firewall::Ports>) -> Self {
        self.ports = Some(ports);
        self
    }

    /// Lets in exactly the node ports `served` listens on.
    async fn sync_ports(&self, served: &EdgeState) -> Result<(), EdgeError> {
        let Some(ports) = &self.ports else {
            return Ok(());
        };
        ports
            .sync(&firewall::node_ports(served))
            .await
            .map_err(|e| EdgeError::Failed(format!("the host firewall: {e}")))
    }

    /// Asks One through `asker` (the link's runtime) for the certificates it keeps, and hands it
    /// those the proxy obtains. Without one, nothing leaves the node and nothing is fetched.
    pub fn set_asker(&self, asker: Arc<dyn Asker>) {
        let _ = self.asker.set(asker);
    }

    /// Takes into the proxy's store what One keeps for `hosts` that lasts longer than what the
    /// proxy holds (everything, on a node that holds nothing). Returns how many were taken; a
    /// failure is logged, and the proxy obtains its own then.
    async fn fetch_kept(&self, settings: &EdgeSettings, hosts: &[String]) -> usize {
        let Some(asker) = self.asker.get() else {
            return 0;
        };
        if hosts.is_empty() {
            return 0;
        }
        let mut held = Vec::new();
        for host in hosts {
            held.push(Held {
                host: host.clone(),
                not_after: self.provider.holding(host).await,
            });
        }
        let payload = serde_json::to_value(Fetch { hosts: held }).unwrap_or_default();
        let fetched = match asker.ask(FETCH, payload).await {
            Ok(answer) => serde_json::from_value::<Fetched>(answer).unwrap_or_default(),
            Err(e) => {
                tracing::debug!(error = %e, "edge: One's kept certificates were not fetched");
                return 0;
            }
        };
        let taken: Vec<IssuedCertificate> = fetched
            .certificates
            .into_iter()
            .filter(|c| hosts.contains(&c.host))
            .collect();
        if taken.is_empty() {
            return 0;
        }
        match self.provider.adopt(settings, &taken).await {
            Ok(()) => taken.len(),
            Err(e) => {
                tracing::warn!(error = %e, "edge: One's kept certificates could not be stored");
                0
            }
        }
    }

    /// Hands One the certificates the proxy obtained since the last time, and those One did not
    /// take before (its link was down). Returns how many One took. A certificate One refuses (a
    /// host no resource here answers) is dropped.
    async fn keep_issued(&self) -> usize {
        let Some(asker) = self.asker.get() else {
            return 0;
        };
        let mut unkept = self.unkept.lock().await;
        match self.provider.issued().await {
            Ok(obtained) => {
                for c in obtained {
                    unkept.insert(c.host.clone(), c);
                }
            }
            Err(e) => tracing::warn!(error = %e, "edge: the obtained certificates were not read"),
        }
        let mut taken = 0;
        let hosts: Vec<String> = unkept.keys().cloned().collect();
        for host in hosts {
            let Some(c) = unkept.get(&host) else {
                continue;
            };
            match asker
                .ask(KEEP, serde_json::to_value(c).unwrap_or_default())
                .await
            {
                Ok(_) => {
                    unkept.remove(&host);
                    taken += 1;
                }
                Err(AskError::Refused { code, message }) => {
                    tracing::warn!(%host, %code, %message, "edge: One does not keep this certificate");
                    unkept.remove(&host);
                }
                Err(e) => {
                    tracing::debug!(%host, error = %e, "edge: a certificate waits for One");
                }
            }
        }
        taken
    }

    /// Hands One what the proxy obtained, and takes what One keeps that lasts longer than what
    /// the proxy holds (a renewal on another node serving the same host). Returns how many
    /// certificates went each way.
    pub async fn sync_certificates(&self) -> (usize, usize) {
        let kept = self.keep_issued().await;
        let state = {
            let sent = self.sent.lock().await;
            sent.combined(sent.generation)
        };
        let fetched = self.fetch_kept(&state.settings, &acme_hosts(&state)).await;
        (kept, fetched)
    }

    /// Starts the proxy with `start` before the first apply.
    #[must_use]
    pub fn starting_with(mut self, start: Arc<dyn Start>) -> Self {
        self.start = Some(start);
        self
    }

    /// The provider.
    #[must_use]
    pub fn provider(&self) -> &Arc<dyn EdgeProvider> {
        &self.provider
    }

    async fn resolve_all(&self, upstreams: &[Upstream]) -> Vec<Upstream> {
        let mut out = Vec::new();
        for u in upstreams {
            if u.address.is_some() {
                out.push(u.clone());
                continue;
            }
            for address in self.resolver.addresses(&u.process, u.port).await {
                out.push(Upstream {
                    address: Some(address),
                    ..u.clone()
                });
            }
        }
        out
    }

    /// `state` with every upstream resolved to the ready replicas' addresses.
    pub async fn resolve(&self, state: &EdgeState) -> EdgeState {
        let mut resolved = state.clone();
        for r in &mut resolved.http_routes {
            r.upstreams = self.resolve_all(&r.upstreams).await;
        }
        for r in &mut resolved.l4_routes {
            r.upstreams = self.resolve_all(&r.upstreams).await;
        }
        resolved
    }

    /// Serves `state` for the whole node (it replaces every scope).
    ///
    /// # Errors
    /// See [`Edge::apply_scoped`].
    pub async fn apply(&self, state: &EdgeState) -> Result<Applied, EdgeError> {
        self.apply_scoped(None, state).await
    }

    /// Serves `state` for one workload's `scope` (H05's scoped `apply`: One sends one workload
    /// at a time), combined with the other scopes into the proxy's one state; `None` replaces
    /// every scope. Generations are One's, per scope; the combined state gets the agent's own,
    /// always higher. The proxy starts with the first route, never for an empty state.
    ///
    /// # Errors
    /// `Stale` for an older generation of the scope; `Invalid` when the scopes together cannot
    /// be served; the provider's; `Unavailable` when the proxy could not start.
    pub async fn apply_scoped(
        &self,
        scope: Option<&str>,
        state: &EdgeState,
    ) -> Result<Applied, EdgeError> {
        let mut sent = self.sent.lock().await;
        let key = scope.unwrap_or_default().to_owned();
        if let Some(before) = sent.scopes.get(&key) {
            if state.generation < before.generation {
                return Err(EdgeError::Stale {
                    applied: before.generation,
                    offered: state.generation,
                });
            }
            if state.generation == before.generation {
                return Ok(Applied {
                    generation: state.generation,
                });
            }
        }
        let mut next = sent.clone();
        if scope.is_none() {
            next.scopes.clear();
        }
        next.scopes.insert(key, state.clone());
        if let Some(changed) = scope {
            gateway_scopes::guard(&sent, &next, changed)?;
        }
        next.generation = if scope.is_none() {
            state.generation
        } else {
            (sent.generation + 1).max(state.generation)
        };
        // Upstreams resolved first: One names processes, the problems are the served state's.
        let resolved = self.resolve(&next.combined(next.generation)).await;
        if let Some(p) = resolved.problems().first() {
            return Err(EdgeError::Invalid(format!("{}: {}", p.at, p.message)));
        }
        // Nothing to serve and nothing served yet: the proxy is not started for it.
        if !next.is_empty() || self.provider.served().await.is_some() {
            if let Some(start) = &self.start {
                start.start().await.map_err(EdgeError::Unavailable)?;
            }
            // A host the proxy holds no certificate for gets One's kept one before it is served
            // (a replaced node orders nothing again, A-H06-12).
            let mut missing = Vec::new();
            for host in acme_hosts(&resolved) {
                if self.provider.holding(&host).await.is_none() {
                    missing.push(host);
                }
            }
            self.fetch_kept(&resolved.settings, &missing).await;
            self.provider
                .apply(&for_the_proxy(resolved.clone()))
                .await?;
        }
        // The node ports the proxy now listens on, and no others the agent opened. Before the state
        // is taken as sent, so a refusal has One send it again.
        self.sync_ports(&resolved).await?;
        // Certificates written into process files (decision 10c): on each state that carries them,
        // so a renewal reaches the processes.
        for c in state
            .certificates
            .iter()
            .filter(|c| !c.deliver_to.is_empty())
        {
            self.resolver.deliver(c).await;
        }
        self.keep(&next);
        self.remember_access(&next);
        *sent = next;
        Ok(Applied {
            generation: state.generation,
        })
    }

    /// Remembers each route's `access_log` of `sent`.
    fn remember_access(&self, sent: &Sent) {
        let access = sent
            .scopes
            .values()
            .flat_map(|s| s.http_routes.iter())
            .map(|r| (r.id.clone(), r.access_log))
            .collect();
        *self
            .access
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = access;
    }

    /// The processes of what One sent, by the way a request takes to them (spec 088): through
    /// the app gateway, or past it.
    pub async fn ways(&self) -> Ways {
        let sent = self.sent.lock().await;
        let state = sent.combined(sent.generation);
        drop(sent);
        Ways::of(&state)
    }

    /// The `access_log` of the served route `route`; `None` for a route not served (the edge's
    /// own answers).
    #[must_use]
    pub fn access_log(&self, route: &str) -> Option<ever_one_edge_api::AccessLog> {
        self.access
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(route)
            .copied()
    }

    /// Writes `sent` without certificate keys to `edge.json`.
    fn keep(&self, sent: &Sent) {
        let Some(path) = &self.path else {
            return;
        };
        let mut kept = sent.clone();
        for state in kept.scopes.values_mut() {
            for c in &mut state.certificates {
                c.key_pem.clear();
            }
        }
        let write = || -> std::io::Result<()> {
            if let Some(dir) = path.parent() {
                std::fs::create_dir_all(dir)?;
            }
            let tmp = path.with_extension("tmp");
            std::fs::write(&tmp, serde_json::to_vec(&kept).unwrap_or_default())?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))?;
            }
            std::fs::rename(&tmp, path)
        };
        if let Err(e) = write() {
            tracing::warn!(error = %e, "edge: the state could not be kept");
        }
    }

    /// Serves what was kept on disk (after the agent started), when there is any: every route
    /// except those served with a certificate One holds, whose keys were not kept. Each scope is
    /// kept one generation below the one One sent, so One's next `edge.apply` of that generation
    /// (with the keys) is served in full.
    ///
    /// # Errors
    /// The provider's.
    pub async fn restore(&self) -> Result<Option<Applied>, EdgeError> {
        let Some(path) = &self.path else {
            return Ok(None);
        };
        let Some(mut kept) = std::fs::read(path)
            .ok()
            .and_then(|b| serde_json::from_slice::<Sent>(&b).ok())
        else {
            return Ok(None);
        };
        for state in kept.scopes.values_mut() {
            state
                .http_routes
                .retain(|r| !matches!(r.tls, Tls::Certificate { .. }));
            state.certificates.clear();
            state.generation = state.generation.saturating_sub(1);
        }
        kept.generation = kept.generation.saturating_sub(1);
        let mut sent = self.sent.lock().await;
        if kept.is_empty() {
            self.remember_access(&kept);
            *sent = kept;
            return Ok(None);
        }
        if let Some(start) = &self.start {
            start.start().await.map_err(EdgeError::Unavailable)?;
        }
        let combined = kept.combined(kept.generation);
        let applied = self.provider.apply(&self.resolve(&combined).await).await?;
        self.remember_access(&kept);
        // The rules outlive the agent; a refusal waits for One's next state.
        if let Err(e) = self.sync_ports(&combined).await {
            tracing::warn!(error = %e, "edge: the kept state's node ports");
        }
        *sent = kept;
        Ok(Some(applied))
    }

    /// Switches each route whose ready upstreams changed, and serves the state again if the
    /// proxy lost it. Returns the routes switched.
    ///
    /// # Errors
    /// The provider's.
    pub async fn refresh(&self) -> Result<Vec<String>, EdgeError> {
        let sent = self.sent.lock().await;
        let Some(served) = self.provider.served().await else {
            return Ok(Vec::new());
        };
        self.provider.ensure().await?;
        let served: BTreeMap<String, Vec<Upstream>> = served
            .http_routes
            .into_iter()
            .map(|r| (r.id, r.upstreams))
            .chain(served.l4_routes.into_iter().map(|r| (r.id, r.upstreams)))
            .collect();
        let combined = sent.combined(sent.generation);
        // Layer-4 routes follow readiness the same way (decision 16).
        let routes = combined
            .http_routes
            .iter()
            .map(|r| (&r.id, &r.upstreams))
            .chain(combined.l4_routes.iter().map(|r| (&r.id, &r.upstreams)));
        let mut switched = Vec::new();
        for (id, upstreams) in routes {
            let now = self.resolve_all(upstreams).await;
            if served.get(id).is_some_and(|before| *before != now) {
                self.provider.set_upstreams(id, &now).await?;
                switched.push(id.clone());
            }
        }
        Ok(switched)
    }
}

/// The edge's in-flight counts for the node runtime's drain (spec 026 / H05 decision 13).
pub struct EdgeInFlight(pub Arc<dyn EdgeProvider>);

#[async_trait]
impl crate::workloads::InFlight for EdgeInFlight {
    /// The requests in flight to every upstream at `ip`; none once the proxy lists other
    /// upstreams but none at `ip`; `None` when the proxy lists nothing or does not answer.
    async fn in_flight(&self, ip: &str) -> Option<u64> {
        let loads = self.0.in_flight().await.ok()?;
        if loads.is_empty() {
            return None;
        }
        let prefix = format!("{ip}:");
        Some(
            loads
                .iter()
                .filter(|l| l.address.starts_with(&prefix))
                .map(|l| l.in_flight)
                .sum(),
        )
    }
}

/// Runs [`Edge::refresh`] every [`REFRESH_EVERY`] and [`Edge::sync_certificates`] every
/// [`CERTIFICATES_EVERY`] until `cancel`.
pub async fn refresh_loop(edge: Arc<Edge>, cancel: tokio_util::sync::CancellationToken) {
    let mut synced = tokio::time::Instant::now();
    loop {
        tokio::select! {
            () = cancel.cancelled() => return,
            () = tokio::time::sleep(REFRESH_EVERY) => {}
        }
        if synced.elapsed() >= CERTIFICATES_EVERY {
            synced = tokio::time::Instant::now();
            let (kept, fetched) = edge.sync_certificates().await;
            if kept + fetched > 0 {
                tracing::info!(kept, fetched, "edge: certificates synced with One");
            }
        }
        match edge.refresh().await {
            Ok(switched) if !switched.is_empty() => {
                tracing::info!(routes = ?switched, "edge: upstreams switched");
            }
            Ok(_) => {}
            Err(e) => tracing::warn!(error = %e, "edge: the refresh failed"),
        }
    }
}

fn failure(e: &EdgeError) -> Outcome {
    match e {
        EdgeError::Stale { .. } => Outcome::error(ErrorCode::CONFLICT, e.to_string()),
        EdgeError::Invalid(_) => Outcome::error(ErrorCode::INVALID, e.to_string()),
        EdgeError::Unsupported(_) => Outcome::error(ErrorCode::UNSUPPORTED, e.to_string()),
        EdgeError::NotFound(_) => Outcome::error(ErrorCode::NOT_FOUND, e.to_string()),
        EdgeError::Unavailable(_) | EdgeError::Failed(_) => Outcome::failed(
            e.to_string(),
            Failure::new("edge", "fix the cause and send the same edge state again"),
        ),
    }
}

/// `edge.apply`: payload `{ "state": EdgeState, "scope"? }` (a task by the catalogue): with a
/// scope, the routes of one workload (`<environment>/<resource>`), combined with the others'. The
/// answer: `{ "generation", "certificates": [CertificateStatus] }`.
pub struct EdgeApply(pub Arc<Edge>);

#[async_trait]
impl CommandHandler for EdgeApply {
    async fn handle(&self, command: &Command) -> Outcome {
        let Ok(state) = serde_json::from_value::<EdgeState>(command.payload["state"].clone())
        else {
            return Outcome::error(ErrorCode::INVALID, "`state` is the node's edge state");
        };
        let scope = match command.payload.get("scope") {
            None | Some(serde_json::Value::Null) => None,
            Some(serde_json::Value::String(s)) if !s.is_empty() => Some(s.as_str()),
            Some(_) => {
                return Outcome::error(ErrorCode::INVALID, "`scope` is a workload's scope key");
            }
        };
        match self.0.apply_scoped(scope, &state).await {
            Ok(applied) => {
                let certificates = self.0.provider.certificates().await.unwrap_or_default();
                Outcome::Ok {
                    value: json!({
                        "generation": applied.generation,
                        "certificates": certificates,
                    }),
                }
            }
            Err(e) => failure(&e),
        }
    }

    async fn run_task(&self, command: &Command, _task: &TaskContext) -> Outcome {
        self.handle(command).await
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::{Arc, Mutex, PoisonError};

    use async_trait::async_trait;
    use ever_one_edge_api::fake::FakeEdge;
    use ever_one_edge_api::{CertificateBundle, EdgeState, HttpRoute, Tls, Upstream};
    use ever_one_node_proto::command::{Command, Outcome};
    use serde_json::json;

    use ever_one_edge_api::{EdgeError, EdgeProvider as _};

    use super::{Edge, EdgeApply, Resolve};
    use crate::link::CommandHandler as _;

    /// Ready addresses per process key, changed by the test.
    #[derive(Default)]
    struct Ready(Mutex<BTreeMap<String, Vec<String>>>);

    impl Ready {
        fn set(&self, key: &str, addresses: &[&str]) {
            self.0
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(
                    key.into(),
                    addresses.iter().map(|a| (*a).to_owned()).collect(),
                );
        }
    }

    #[async_trait]
    impl Resolve for Ready {
        async fn addresses(&self, key: &str, port: u16) -> Vec<String> {
            self.0
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .get(key)
                .map(|a| a.iter().map(|ip| format!("{ip}:{port}")).collect())
                .unwrap_or_default()
        }
    }

    fn state(generation: u64) -> EdgeState {
        let mut r = HttpRoute::new(
            "res_a/http",
            &["web.test"],
            vec![Upstream {
                process: "res_a/web".into(),
                port: 8080,
                address: None,
            }],
        );
        r.tls = Tls::None;
        EdgeState {
            generation,
            http_routes: vec![r],
            ..EdgeState::default()
        }
    }

    fn served(edge: &FakeEdge) -> Vec<String> {
        edge.state().http_routes[0]
            .upstreams
            .iter()
            .filter_map(|u| u.address.clone())
            .collect()
    }

    /// A certificate sent only for process files (decision 10c) is not loaded
    /// into the proxy, where it would answer its host for any route; one a route names is, files
    /// or not.
    #[tokio::test]
    async fn a_certificate_sent_only_for_files_stays_out_of_the_proxy() {
        use ever_one_edge_api::DeliverTo;

        let ready = Arc::new(Ready::default());
        ready.set("res_a/web", &["10.0.0.2"]);
        let fake = FakeEdge::new();
        let edge = Edge::new(Arc::new(fake.clone()), ready, None);
        let bundle = |id: &str, host: &str| CertificateBundle {
            id: id.into(),
            hosts: vec![host.into()],
            chain_pem: "CHAIN".into(),
            key_pem: "KEY".into(),
            deliver_to: vec![DeliverTo {
                process: "res_a/db".into(),
                path: "/tls/key.pem".into(),
            }],
        };
        let mut s = state(1);
        s.http_routes[0].tls = Tls::Certificate {
            id: "crt_route".into(),
        };
        s.certificates = vec![
            bundle("crt_route", "web.test"),
            bundle("crt_files", "db.test"),
        ];
        edge.apply(&s).await.unwrap();
        let loaded: Vec<String> = fake
            .state()
            .certificates
            .iter()
            .map(|c| c.id.clone())
            .collect();
        assert_eq!(loaded, vec!["crt_route".to_owned()]);
    }

    /// One sends process keys; the provider gets the ready replicas' addresses, and readiness
    /// changes switch them without a new state (decisions 2 and 3).
    #[tokio::test]
    async fn upstreams_follow_readiness() {
        let ready = Arc::new(Ready::default());
        ready.set("res_a/web", &["10.0.0.2"]);
        let fake = FakeEdge::new();
        let edge = Edge::new(Arc::new(fake.clone()), ready.clone(), None);
        edge.apply(&state(1)).await.unwrap();
        assert_eq!(served(&fake), vec!["10.0.0.2:8080"]);
        assert!(edge.refresh().await.unwrap().is_empty(), "nothing changed");

        ready.set("res_a/web", &["10.0.0.2", "10.0.0.3"]);
        assert_eq!(edge.refresh().await.unwrap(), vec!["res_a/http"]);
        assert_eq!(served(&fake), vec!["10.0.0.2:8080", "10.0.0.3:8080"]);
        assert_eq!(fake.state().generation, 1, "no new state");

        ready.set("res_a/web", &["10.0.0.3"]);
        edge.refresh().await.unwrap();
        assert_eq!(served(&fake), vec!["10.0.0.3:8080"]);
    }

    /// Decision 16: a layer-4 route's upstreams follow readiness too, without a new state.
    #[tokio::test]
    async fn layer4_upstreams_follow_readiness() {
        let ready = Arc::new(Ready::default());
        ready.set("res_db/sql", &["10.0.0.5"]);
        let fake = FakeEdge::new();
        let edge = Edge::new(Arc::new(fake.clone()), ready.clone(), None);
        let mut s = state(1);
        s.l4_routes = vec![ever_one_edge_api::L4Route {
            id: "res_db/sql".into(),
            node_port: 15432,
            protocol: ever_one_edge_api::L4Protocol::Tcp,
            tls: ever_one_edge_api::L4Tls::None,
            hosts: Vec::new(),
            ip_allow: Vec::new(),
            proxy_protocol: ever_one_edge_api::ProxyProtocol::None,
            upstreams: vec![Upstream {
                process: "res_db/sql".into(),
                port: 5432,
                address: None,
            }],
            health: None,
        }];
        edge.apply(&s).await.unwrap();
        let l4 = |fake: &FakeEdge| -> Vec<String> {
            fake.state().l4_routes[0]
                .upstreams
                .iter()
                .filter_map(|u| u.address.clone())
                .collect()
        };
        assert_eq!(l4(&fake), vec!["10.0.0.5:5432"]);
        ready.set("res_db/sql", &["10.0.0.6"]);
        assert_eq!(edge.refresh().await.unwrap(), vec!["res_db/sql"]);
        assert_eq!(l4(&fake), vec!["10.0.0.6:5432"]);
        assert_eq!(fake.state().generation, 1, "no new state");
    }

    /// The command: the state in, the generation and certificate status out; an older
    /// generation is a conflict.
    #[tokio::test]
    async fn the_command_answers_with_certificates() {
        let ready = Arc::new(Ready::default());
        let fake = FakeEdge::new();
        let edge = Arc::new(Edge::new(Arc::new(fake.clone()), ready, None));
        let mut s = state(3);
        s.http_routes[0].tls = Tls::Acme;
        s.http_routes[0].upstreams[0].address = Some("10.0.0.9:8080".into());
        let command = |state: &EdgeState| Command {
            id: "cmd_1".into(),
            key: "k".into(),
            name: "edge.apply".into(),
            payload: json!({ "state": state }),
            expires_at_ms: None,
            principal: None,
            plan: None,
            sig: None,
        };
        let Outcome::Ok { value } = EdgeApply(edge.clone()).handle(&command(&s)).await else {
            panic!("applied");
        };
        assert_eq!(value["generation"], 3);
        assert_eq!(value["certificates"][0]["host"], "web.test");
        let older = EdgeApply(edge).handle(&command(&state(2))).await;
        assert!(
            matches!(older, Outcome::Error { ref code, .. } if code.as_str() == "conflict"),
            "{older:?}"
        );
    }

    /// Scopes (one workload each) combine into one proxy state: a scope's routes are replaced
    /// by its next state, an empty one removes them, an older one is refused; an empty first
    /// state starts nothing.
    #[tokio::test]
    async fn workload_scopes_combine_into_one_state() {
        let ready = Arc::new(Ready::default());
        let fake = FakeEdge::new();
        let edge = Edge::new(Arc::new(fake.clone()), ready, None);
        let scoped = |id: &str, host: &str, generation: u64| {
            let mut r = HttpRoute::new(
                id,
                &[host],
                vec![Upstream {
                    process: format!("{id}/web"),
                    port: 80,
                    address: Some("10.0.0.2:80".into()),
                }],
            );
            r.tls = Tls::None;
            EdgeState {
                generation,
                http_routes: vec![r],
                ..EdgeState::default()
            }
        };
        let empty = |generation| EdgeState {
            generation,
            ..EdgeState::default()
        };
        edge.apply_scoped(Some("env_1/res_a"), &empty(5))
            .await
            .unwrap();
        assert!(fake.served().await.is_none(), "nothing started for nothing");

        edge.apply_scoped(Some("env_1/res_a"), &scoped("res_a/http", "a.test", 10))
            .await
            .unwrap();
        edge.apply_scoped(Some("env_1/res_b"), &scoped("res_b/http", "b.test", 7))
            .await
            .unwrap();
        let ids = |f: &FakeEdge| -> Vec<String> {
            f.state().http_routes.into_iter().map(|r| r.id).collect()
        };
        assert_eq!(ids(&fake), vec!["res_a/http", "res_b/http"]);
        let first = fake.state().generation;

        edge.apply_scoped(Some("env_1/res_a"), &scoped("res_a/http", "a2.test", 11))
            .await
            .unwrap();
        assert_eq!(fake.state().http_routes[0].hosts, vec!["a2.test"]);
        assert!(
            fake.state().generation > first,
            "the combined state moves on"
        );
        assert!(matches!(
            edge.apply_scoped(Some("env_1/res_a"), &scoped("res_a/http", "a.test", 9))
                .await,
            Err(EdgeError::Stale {
                applied: 11,
                offered: 9
            })
        ));
        edge.apply_scoped(Some("env_1/res_b"), &empty(8))
            .await
            .unwrap();
        assert_eq!(
            ids(&fake),
            vec!["res_a/http"],
            "a destroyed workload's routes go"
        );
        assert!(
            matches!(
                edge.apply_scoped(Some("env_2/res_c"), &scoped("res_c/http", "a2.test", 1))
                    .await,
                Err(EdgeError::Invalid(_))
            ),
            "a host served twice across scopes is refused"
        );
    }

    /// The kept state has no certificate keys; after a restart, routes with a certificate One
    /// holds wait for One, the others are served again at once.
    #[tokio::test]
    async fn a_restart_serves_the_kept_state_without_keys() {
        let dir = std::env::temp_dir().join(format!("edge-keep-{}", ulid::Ulid::new()));
        let ready = Arc::new(Ready::default());
        ready.set("res_a/web", &["10.0.0.2"]);
        let edge = Edge::new(Arc::new(FakeEdge::new()), ready.clone(), Some(&dir));
        let mut s = state(4);
        let mut secure = HttpRoute::new(
            "res_b/https",
            &["shop.test"],
            vec![Upstream {
                process: "res_b/web".into(),
                port: 80,
                address: Some("10.0.0.5:80".into()),
            }],
        );
        secure.tls = Tls::Certificate { id: "crt_1".into() };
        s.http_routes.push(secure);
        s.certificates.push(CertificateBundle {
            id: "crt_1".into(),
            hosts: vec!["shop.test".into()],
            chain_pem: "-----BEGIN CERTIFICATE-----".into(),
            key_pem: "-----BEGIN PRIVATE KEY----- planted".into(),
            deliver_to: Vec::new(),
        });
        edge.apply(&s).await.unwrap();
        let kept = std::fs::read_to_string(dir.join("edge.json")).unwrap();
        assert!(!kept.contains("planted"), "no key on disk");

        let fake = FakeEdge::new();
        let again = Edge::new(Arc::new(fake.clone()), ready, Some(&dir));
        let applied = again.restore().await.unwrap().unwrap();
        assert_eq!(applied.generation, 3, "one below the kept generation");
        let routes: Vec<String> = fake.state().http_routes.into_iter().map(|r| r.id).collect();
        assert_eq!(routes, vec!["res_a/http"]);
        again.apply(&s).await.unwrap();
        assert_eq!(
            fake.state().http_routes.len(),
            2,
            "One's resend is served in full"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// H05 decision 13: a drain's count is the sum over the replica's upstreams (every port at its
    /// ip, and only its ip); an ip the proxy does not list has nothing in flight; a proxy that lists
    /// nothing cannot tell.
    #[tokio::test]
    async fn the_drain_counts_what_the_proxy_has_in_flight_to_a_replica() {
        use ever_one_edge_api::{
            Applied, CertificateStatus, EdgeError, EdgeProvider, UpstreamLoad,
        };

        use crate::workloads::InFlight as _;

        /// The fake edge, with the loads the test sets.
        struct Loads(FakeEdge, Vec<UpstreamLoad>);

        #[async_trait]
        impl EdgeProvider for Loads {
            fn id(&self) -> &'static str {
                "loads"
            }
            async fn apply(&self, state: &EdgeState) -> Result<Applied, EdgeError> {
                self.0.apply(state).await
            }
            async fn set_upstreams(
                &self,
                route: &str,
                upstreams: &[Upstream],
            ) -> Result<(), EdgeError> {
                self.0.set_upstreams(route, upstreams).await
            }
            async fn certificates(&self) -> Result<Vec<CertificateStatus>, EdgeError> {
                self.0.certificates().await
            }
            async fn served(&self) -> Option<EdgeState> {
                self.0.served().await
            }
            async fn in_flight(&self) -> Result<Vec<UpstreamLoad>, EdgeError> {
                Ok(self.1.clone())
            }
        }

        let load = |address: &str, in_flight| UpstreamLoad {
            address: address.into(),
            in_flight,
            fails: 0,
        };
        let edge = super::EdgeInFlight(Arc::new(Loads(
            FakeEdge::new(),
            vec![
                load("10.0.0.5:8080", 2),
                load("10.0.0.5:9090", 1),
                load("10.0.0.50:8080", 7),
            ],
        )));
        assert_eq!(edge.in_flight("10.0.0.5").await, Some(3));
        assert_eq!(edge.in_flight("10.0.0.6").await, Some(0));
        let blind = super::EdgeInFlight(Arc::new(FakeEdge::new()));
        assert_eq!(blind.in_flight("10.0.0.5").await, None);
    }

    /// One's side of the two certificate asks, in memory: it keeps the longest-lasting
    /// certificate per host (the fake's chains say `not_after=<secs>`), refuses hosts it does not
    /// know, and can be unreachable.
    #[derive(Default)]
    struct One {
        kept: Mutex<BTreeMap<String, (ever_one_edge_api::IssuedCertificate, i64)>>,
        down: std::sync::atomic::AtomicBool,
        keeps: std::sync::atomic::AtomicUsize,
    }

    fn not_after(chain: &str) -> i64 {
        chain
            .split_once("not_after=")
            .and_then(|(_, n)| n.parse().ok())
            .unwrap_or(0)
    }

    #[async_trait]
    impl crate::link::Asker for One {
        async fn ask(
            &self,
            kind: &str,
            payload: serde_json::Value,
        ) -> Result<serde_json::Value, crate::link::AskError> {
            use ever_one_edge_api::kept::{FETCH, Fetch, Fetched, KEEP};
            use std::sync::atomic::Ordering;
            if self.down.load(Ordering::SeqCst) {
                return Err(crate::link::AskError::Timeout);
            }
            let mut kept = self.kept.lock().unwrap_or_else(PoisonError::into_inner);
            match kind {
                KEEP => {
                    let c: ever_one_edge_api::IssuedCertificate =
                        serde_json::from_value(payload).unwrap();
                    self.keeps.fetch_add(1, Ordering::SeqCst);
                    if !c.host.ends_with(".shop.test") {
                        return Err(crate::link::AskError::Refused {
                            code: "forbidden".into(),
                            message: "no resource here answers it".into(),
                        });
                    }
                    let end = not_after(&c.chain_pem);
                    let longer = kept.get(&c.host).is_none_or(|(_, e)| end > *e);
                    if longer {
                        kept.insert(c.host.clone(), (c, end));
                    }
                    Ok(json!({ "kept": longer }))
                }
                FETCH => {
                    let fetch: Fetch = serde_json::from_value(payload).unwrap();
                    let certificates = fetch
                        .hosts
                        .iter()
                        .filter_map(|h| {
                            kept.get(&h.host)
                                .filter(|(_, end)| h.not_after.is_none_or(|held| *end > held))
                                .map(|(c, _)| c.clone())
                        })
                        .collect();
                    Ok(serde_json::to_value(Fetched { certificates }).unwrap())
                }
                other => Err(crate::link::AskError::NotAnswered(other.into())),
            }
        }
    }

    /// Decision 10a (A-H06-12): what a node obtains goes to One; a node that holds nothing for a
    /// host takes One's before serving it (no new order); a renewal on one node reaches the other
    /// at its next sync; a certificate waits while One is unreachable, and one One refuses is
    /// dropped.
    #[tokio::test]
    async fn certificates_go_to_one_and_come_back_to_a_node_that_holds_none() {
        use std::sync::atomic::Ordering;
        let one = Arc::new(One::default());
        let acme = |generation: u64| {
            let mut s = state(generation);
            s.http_routes[0].hosts = vec!["web.shop.test".into()];
            s.http_routes[0].tls = Tls::Acme;
            s.http_routes[0].upstreams[0].address = Some("10.0.0.2:8080".into());
            s
        };
        let node = |fake: &FakeEdge| {
            let edge = Edge::new(Arc::new(fake.clone()), Arc::new(Ready::default()), None);
            edge.set_asker(one.clone());
            edge
        };

        // The first node obtains the certificate itself and hands it to One.
        let (a_fake, b_fake) = (FakeEdge::new(), FakeEdge::new());
        let a = node(&a_fake);
        a.apply(&acme(1)).await.unwrap();
        assert_eq!(a.sync_certificates().await, (0, 0), "nothing obtained yet");
        a_fake.obtain("web.shop.test", "chain-1 not_after=100", "key-1", 100);
        assert_eq!(a.sync_certificates().await, (1, 0));
        assert_eq!(a.sync_certificates().await, (0, 0), "handed once");

        // A second (or replaced) node holds nothing: it serves One's certificate, no new order.
        let b = node(&b_fake);
        b.apply(&acme(1)).await.unwrap();
        assert_eq!(
            b_fake.held("web.shop.test").unwrap().chain_pem,
            "chain-1 not_after=100"
        );
        assert_eq!(
            b.sync_certificates().await,
            (0, 0),
            "nothing newer, nothing back"
        );

        // A renewal on the first node reaches the second at its next sync.
        a_fake.obtain("web.shop.test", "chain-2 not_after=200", "key-2", 200);
        assert_eq!(a.sync_certificates().await, (1, 0));
        assert_eq!(b.sync_certificates().await, (0, 1));
        assert_eq!(b_fake.held("web.shop.test").unwrap().key_pem, "key-2");

        // One unreachable: the renewal waits on the node and goes at the next sync.
        one.down.store(true, Ordering::SeqCst);
        a_fake.obtain("web.shop.test", "chain-3 not_after=300", "key-3", 300);
        assert_eq!(a.sync_certificates().await, (0, 0));
        one.down.store(false, Ordering::SeqCst);
        let before = one.keeps.load(Ordering::SeqCst);
        assert_eq!(a.sync_certificates().await, (1, 0));
        assert_eq!(one.keeps.load(Ordering::SeqCst), before + 1);

        // A host One does not keep for this node: refused once, then dropped.
        a_fake.obtain("elsewhere.test", "chain-x not_after=50", "key-x", 50);
        let before = one.keeps.load(Ordering::SeqCst);
        assert_eq!(a.sync_certificates().await, (0, 0));
        assert_eq!(one.keeps.load(Ordering::SeqCst), before + 1, "asked once");
        a.sync_certificates().await;
        assert_eq!(
            one.keeps.load(Ordering::SeqCst),
            before + 1,
            "not asked again"
        );
    }

    /// The agent reports the modules its edge has, and nothing for the stock image.
    #[test]
    fn the_edge_fact_names_its_modules() {
        use ever_one_edge_caddy::Modules;
        assert_eq!(
            super::fact(super::MODULES),
            None,
            "the stock image has none"
        );
        assert_eq!(super::fact(Modules::default()), None);
        assert_eq!(
            super::fact(Modules {
                rate_limit: true,
                layer4: true,
            }),
            Some(json!({ "modules": ["layer4", "rate_limit"] }))
        );
    }
}
