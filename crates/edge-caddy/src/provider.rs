//! The agent-side applier: [`CaddyEdge`] drives a running Caddy through its admin API (decision
//! 1): `POST /load` with the whole compiled configuration, `PATCH /id/<proxy>/upstreams` to switch
//! a route's upstreams without a reload (decision 2), and certificate status read from Caddy's
//! storage (decision 10).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use ever_one_edge_api::{
    Applied, CertificateStatus, EdgeError, EdgeProvider, EdgeSettings, EdgeState,
    IssuedCertificate, Tls, Upstream, UpstreamLoad,
};
use serde_json::Value;
use tokio::sync::Mutex;

use crate::compile::{Options, compile, proxy_id, upstreams};

/// A request to Caddy's admin API.
#[async_trait]
pub trait Admin: Send + Sync {
    /// `method path` with an optional JSON body: the status and the body.
    ///
    /// # Errors
    /// The admin API cannot be reached (Caddy is not running, the socket is missing).
    async fn call(
        &self,
        method: &str,
        path: &str,
        body: Option<&Value>,
    ) -> Result<(u16, String), String>;
}

/// Where Caddy's files are, as the agent sees them and as Caddy sees them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Layout {
    /// The directory shared with Caddy (the admin socket, extra ACME roots), as the agent sees it.
    pub run_dir: PathBuf,
    /// The same directory inside Caddy's container.
    pub run_dir_in_edge: String,
    /// Caddy's data directory (`XDG_DATA_HOME`) as the agent sees it: the certificates it
    /// obtained are under `caddy/certificates/`.
    pub data_dir: Option<PathBuf>,
}

impl Layout {
    /// The admin socket inside Caddy's container.
    #[must_use]
    pub fn admin_socket_in_edge(&self) -> String {
        format!(
            "{}/{ADMIN_SOCKET}",
            self.run_dir_in_edge.trim_end_matches('/')
        )
    }

    /// The admin socket as the agent sees it.
    #[must_use]
    pub fn admin_socket(&self) -> PathBuf {
        self.run_dir.join(ADMIN_SOCKET)
    }

    /// The access-log socket the agent listens on, as the agent sees it (decision 3a).
    #[must_use]
    pub fn access_socket(&self) -> PathBuf {
        self.run_dir.join(ACCESS_SOCKET)
    }

    /// The gate's socket the agent listens on, as the agent sees it (decision 4a): the proxy's
    /// forward-auth and the sign-in callback.
    #[must_use]
    pub fn gate_socket(&self) -> PathBuf {
        self.run_dir.join(GATE_SOCKET)
    }

    /// The folder of the inner listener's socket (spec 088 decision 8), as the agent sees it: it
    /// belongs to the edge's group, and the gateway's container gets this folder alone.
    #[must_use]
    pub fn inner_folder(&self) -> PathBuf {
        self.run_dir.join(INNER_FOLDER)
    }

    /// The inner listener's socket inside Caddy's container.
    #[must_use]
    pub fn inner_socket_in_edge(&self) -> String {
        format!(
            "{}/{INNER_FOLDER}/{INNER_SOCKET}",
            self.run_dir_in_edge.trim_end_matches('/')
        )
    }

    /// The folder of the app gateway's front sockets (spec 088 decision 8), as the agent sees it:
    /// it belongs to the gateway's user and the edge's group.
    #[must_use]
    pub fn gateway_folder(&self) -> PathBuf {
        self.run_dir.join(GATEWAY_FOLDER)
    }

    /// A front socket of the gateway in that folder, inside Caddy's container.
    #[must_use]
    pub fn gateway_socket_in_edge(&self, name: &str) -> String {
        format!(
            "{}/{GATEWAY_FOLDER}/{name}",
            self.run_dir_in_edge.trim_end_matches('/')
        )
    }

    /// The gateway's front link ([`FRONT_LINK`]), as the agent sees it.
    #[must_use]
    pub fn front_link(&self) -> PathBuf {
        self.run_dir.join(FRONT_LINK)
    }

    /// The gateway's front link inside Caddy's container: what an `app` route dials.
    #[must_use]
    pub fn front_link_in_edge(&self) -> String {
        format!(
            "{}/{FRONT_LINK}",
            self.run_dir_in_edge.trim_end_matches('/')
        )
    }
}

/// The admin socket's file name in the run directory.
pub const ADMIN_SOCKET: &str = "admin.sock";
/// The access-log socket's file name in the run directory: the agent listens, Caddy connects.
pub const ACCESS_SOCKET: &str = "access.sock";
/// The gate's socket's file name in the run directory: the agent listens, Caddy connects
/// (decision 4a).
pub const GATE_SOCKET: &str = "gate.sock";
/// The folder of the inner listener's socket in the run directory (spec 088 decision 8).
pub const INNER_FOLDER: &str = "inner";
/// The inner listener's socket in that folder: Caddy listens, the gateway connects.
pub const INNER_SOCKET: &str = "inner.sock";
/// The folder of the app gateway's front sockets in the run directory: the gateway listens,
/// Caddy connects.
pub const GATEWAY_FOLDER: &str = "gateway";
/// The app gateway's front in the run directory (the agent's alone): a link to the socket of the
/// gateway that serves. A switch moves the link and leaves Caddy's configuration as it is: a reload
/// would close the callers' idle connections, and a request sent on one at that moment is lost
/// (decision 11).
pub const FRONT_LINK: &str = "apps.sock";
/// The extra ACME roots' file name in the run directory.
const ROOTS_FILE: &str = "acme-roots.pem";

/// What the edge's image carries beyond the stock Caddy: the node's own image has both
/// (`deploy/docker/edge/Dockerfile`), and the stock one neither.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Modules {
    /// The rate limiter: a route's rate limits are served.
    pub rate_limit: bool,
    /// The `layer4` app (decision 16): layer-4 routes are served.
    pub layer4: bool,
}

/// Caddy as an [`EdgeProvider`].
pub struct CaddyEdge {
    admin: Arc<dyn Admin>,
    layout: Layout,
    modules: Modules,
    served: Mutex<Option<EdgeState>>,
    /// The socket of the app gateway that serves, as Caddy sees it (the front link names it),
    /// while the node runs one.
    apps: Mutex<Option<String>>,
    /// The chain last reported per host by [`EdgeProvider::issued`].
    reported: Mutex<BTreeMap<String, String>>,
}

impl CaddyEdge {
    /// Caddy behind `admin`, its files at `layout`, from the stock image (no [`Modules`]).
    #[must_use]
    pub fn new(admin: Arc<dyn Admin>, layout: Layout) -> Self {
        Self {
            admin,
            layout,
            modules: Modules::default(),
            served: Mutex::new(None),
            apps: Mutex::new(None),
            reported: Mutex::new(BTreeMap::new()),
        }
    }

    /// The same, for an image that carries `modules`.
    #[must_use]
    pub const fn with_modules(mut self, modules: Modules) -> Self {
        self.modules = modules;
        self
    }

    /// Hands the routes of `app` to the gateway's front socket `socket` (as Caddy sees it, see
    /// [`Layout::gateway_socket_in_edge`]), or to none (spec 088 decision 11: new requests go to
    /// the new gateway, those under way finish where they are). From one gateway to the next only
    /// the front link moves ([`FRONT_LINK`]); to the first, or to none, the state that is served
    /// is served again.
    ///
    /// # Errors
    /// The link cannot be moved, or the configuration does not load; the socket stays the one
    /// before.
    pub async fn front(&self, socket: Option<String>) -> Result<(), EdgeError> {
        let served = self.served.lock().await;
        if let Some(socket) = &socket {
            self.point(socket).await?;
        }
        let next = socket.is_some();
        let before = std::mem::replace(&mut *self.apps.lock().await, socket);
        if before.is_some() && next {
            return Ok(());
        }
        let Some(state) = served.as_ref() else {
            return Ok(());
        };
        let loaded = match self.config(state).await {
            Ok(config) => self.load(&config).await,
            Err(error) => Err(error),
        };
        if loaded.is_err() {
            *self.apps.lock().await = before;
        }
        loaded
    }

    /// The socket of the gateway that serves, which the front link names.
    pub async fn front_socket(&self) -> Option<String> {
        self.apps.lock().await.clone()
    }

    /// Moves the front link to `socket` (in the run directory, as Caddy sees it) at once: a
    /// request that connects after it reaches the gateway there. The link names the socket from
    /// the run directory (`gateway/apps-<n>.sock`), so it leads to the same socket on the host and
    /// in Caddy's container.
    #[cfg(unix)]
    async fn point(&self, socket: &str) -> Result<(), EdgeError> {
        let root = format!("{}/", self.layout.run_dir_in_edge.trim_end_matches('/'));
        let target = socket
            .strip_prefix(&root)
            .filter(|t| !t.is_empty() && t.split('/').all(|part| part != ".." && !part.is_empty()))
            .ok_or_else(|| {
                EdgeError::Unsupported(format!(
                    "the gateway's socket {socket} is not in the edge's run directory {root}"
                ))
            })?;
        let link = self.layout.front_link();
        let next = self.layout.run_dir.join(format!("{FRONT_LINK}.next"));
        let failed =
            |e: std::io::Error| EdgeError::Failed(format!("the gateway's front link: {e}"));
        if let Err(e) = tokio::fs::remove_file(&next).await
            && e.kind() != std::io::ErrorKind::NotFound
        {
            return Err(failed(e));
        }
        tokio::fs::symlink(target, &next).await.map_err(failed)?;
        tokio::fs::rename(&next, &link).await.map_err(failed)
    }

    /// Caddy and the gateway run on Linux nodes only.
    #[cfg(not(unix))]
    #[allow(
        clippy::unused_async,
        clippy::unused_self,
        reason = "the same call as on a node"
    )]
    async fn point(&self, _socket: &str) -> Result<(), EdgeError> {
        Err(EdgeError::Unsupported(
            "the app gateway's front link needs a unix host".into(),
        ))
    }

    /// Caddy's whole configuration for `state`, with the extra roots written where Caddy reads
    /// them.
    async fn config(&self, state: &EdgeState) -> Result<Value, EdgeError> {
        let roots = state
            .settings
            .acme
            .as_ref()
            .and_then(|a| a.directory_roots_pem.as_deref());
        let directory_roots_file = match roots {
            Some(pem) => {
                tokio::fs::write(self.layout.run_dir.join(ROOTS_FILE), pem)
                    .await
                    .map_err(|e| EdgeError::Failed(format!("the ACME roots: {e}")))?;
                Some(format!(
                    "{}/{ROOTS_FILE}",
                    self.layout.run_dir_in_edge.trim_end_matches('/')
                ))
            }
            None => None,
        };
        let options = Options {
            admin_socket: self.layout.admin_socket_in_edge(),
            directory_roots_file,
            access_log_socket: Some(format!(
                "{}/{ACCESS_SOCKET}",
                self.layout.run_dir_in_edge.trim_end_matches('/')
            )),
            gate_socket: Some(format!(
                "{}/{GATE_SOCKET}",
                self.layout.run_dir_in_edge.trim_end_matches('/')
            )),
            apps_socket: self
                .apps
                .lock()
                .await
                .as_ref()
                .map(|_| self.layout.front_link_in_edge()),
            inner_socket: Some(self.layout.inner_socket_in_edge()),
            rate_limit_module: self.modules.rate_limit,
            layer4_module: self.modules.layer4,
        };
        compile(state, &options).map_err(|r| EdgeError::Unsupported(r.to_string()))
    }

    async fn load(&self, config: &Value) -> Result<(), EdgeError> {
        let (status, body) = self
            .admin
            .call("POST", "/load", Some(config))
            .await
            .map_err(EdgeError::Unavailable)?;
        if status == 200 {
            Ok(())
        } else {
            Err(EdgeError::Failed(format!("load answered {status}: {body}")))
        }
    }

    /// The certificate and key Caddy obtained for `host`, when it has.
    async fn obtained(&self, host: &str) -> Option<(String, String)> {
        let root = self.layout.data_dir.as_ref()?.join("caddy/certificates");
        let mut issuers = tokio::fs::read_dir(&root).await.ok()?;
        let name = safe_key(host);
        while let Ok(Some(issuer)) = issuers.next_entry().await {
            let dir = issuer.path().join(&name);
            let chain = read(&dir.join(format!("{name}.crt"))).await;
            let key = read(&dir.join(format!("{name}.key"))).await;
            if let (Some(chain), Some(key)) = (chain, key) {
                return Some((chain, key));
            }
        }
        None
    }
}

async fn read(path: &Path) -> Option<String> {
    tokio::fs::read_to_string(path).await.ok()
}

/// Writes `certificate` where Caddy's storage keeps what `issuer` obtained:
/// `<issuer>/<host>/<host>.crt|.key|.json`, the key readable by its owner only.
async fn store(issuer: &Path, certificate: &IssuedCertificate) -> std::io::Result<()> {
    let name = safe_key(&certificate.host);
    let dir = issuer.join(&name);
    tokio::fs::create_dir_all(&dir).await?;
    let key = dir.join(format!("{name}.key"));
    tokio::fs::write(&key, &certificate.key_pem).await?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        tokio::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o600)).await?;
    }
    tokio::fs::write(dir.join(format!("{name}.crt")), &certificate.chain_pem).await?;
    let meta = serde_json::json!({ "sans": [certificate.host] });
    tokio::fs::write(dir.join(format!("{name}.json")), meta.to_string()).await
}

/// The directory Caddy's storage keeps an ACME issuer's certificates under: the directory URL's
/// host (with its port) and path, `/` turned into `-` (`acme-v02.api.letsencrypt.org-directory`),
/// cleaned the way its storage keys are.
#[must_use]
pub fn issuer_key(directory: &str) -> String {
    let rest = directory.split_once("://").map_or(directory, |(_, r)| r);
    let (host, path) = rest.split_once('/').unwrap_or((rest, ""));
    let path = path.split(['?', '#']).next().unwrap_or_default();
    let path = path.replace(['/', '\\'], "-");
    let path = path.trim_matches('-');
    if path.is_empty() {
        safe_key(host)
    } else {
        safe_key(&format!("{host}-{path}"))
    }
}

/// A storage key as Caddy's storage cleans it: lower case, `:` to `-`, `*` to `wildcard_`, `+` to
/// `_plus_`, spaces to `_`, `..` dropped, and nothing but word characters, `@`, `.` and `-` kept.
fn safe_key(key: &str) -> String {
    key.trim()
        .to_lowercase()
        .replace(' ', "_")
        .replace('+', "_plus_")
        .replace('*', "wildcard_")
        .replace(':', "-")
        .replace("..", "")
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '@' | '.' | '-'))
        .collect()
}

/// The first certificate of `pem`: when it stops being valid (Unix seconds) and its issuer's
/// common name.
#[must_use]
pub fn validity(pem: &str) -> Option<(i64, Option<String>)> {
    let (_, block) = x509_parser::pem::parse_x509_pem(pem.as_bytes()).ok()?;
    let cert = block.parse_x509().ok()?;
    let issuer = cert
        .issuer()
        .iter_common_name()
        .next()
        .and_then(|cn| cn.as_str().ok())
        .map(str::to_owned);
    Some((cert.validity().not_after.timestamp(), issuer))
}

/// The hosts served with an ACME certificate, and those served with one One sent (with it).
fn tls_hosts(state: &EdgeState) -> (Vec<String>, Vec<(String, String)>) {
    let mut acme = Vec::new();
    let mut provided = Vec::new();
    for r in &state.http_routes {
        match &r.tls {
            Tls::Acme => acme.extend(r.hosts.iter().cloned()),
            Tls::Certificate { id } => {
                let chain = state
                    .certificates
                    .iter()
                    .find(|c| &c.id == id)
                    .map_or_default(|c| c.chain_pem.clone());
                provided.extend(r.hosts.iter().map(|h| (h.clone(), chain.clone())));
            }
            Tls::None | Tls::UpstreamTerminated { .. } => {}
        }
    }
    acme.sort();
    acme.dedup();
    provided.sort();
    provided.dedup();
    (acme, provided)
}

#[async_trait]
impl EdgeProvider for CaddyEdge {
    fn id(&self) -> &'static str {
        "caddy"
    }

    async fn apply(&self, state: &EdgeState) -> Result<Applied, EdgeError> {
        let mut served = self.served.lock().await;
        if let Some(now) = served.as_ref() {
            if state.generation < now.generation {
                return Err(EdgeError::Stale {
                    applied: now.generation,
                    offered: state.generation,
                });
            }
            if state.generation == now.generation {
                return Ok(Applied {
                    generation: now.generation,
                });
            }
        }
        if let Some(p) = state.problems().first() {
            return Err(EdgeError::Invalid(format!("{}: {}", p.at, p.message)));
        }
        let config = self.config(state).await?;
        self.load(&config).await?;
        *served = Some(state.clone());
        Ok(Applied {
            generation: state.generation,
        })
    }

    async fn set_upstreams(&self, route: &str, list: &[Upstream]) -> Result<(), EdgeError> {
        let mut served = self.served.lock().await;
        // A layer-4 route (decision 16): the configuration again, since a route without
        // upstreams has no proxy to patch.
        let layer4 = served
            .as_ref()
            .filter(|s| s.l4_routes.iter().any(|r| r.id == route))
            .map(|s| {
                let mut next = s.clone();
                for r in next.l4_routes.iter_mut().filter(|r| r.id == route) {
                    r.upstreams = list.to_vec();
                }
                next
            });
        if let Some(next) = layer4 {
            let config = self.config(&next).await?;
            self.load(&config).await?;
            *served = Some(next);
            return Ok(());
        }
        let found = served
            .as_mut()
            .and_then(|s| s.http_routes.iter_mut().find(|r| r.id == route))
            .ok_or_else(|| EdgeError::NotFound(route.to_owned()))?;
        let path = format!("/id/{}/upstreams", proxy_id(route));
        let (status, body) = self
            .admin
            .call("PATCH", &path, Some(&upstreams(list)))
            .await
            .map_err(EdgeError::Unavailable)?;
        if status != 200 {
            return Err(EdgeError::Failed(format!(
                "the upstream switch answered {status}: {body}"
            )));
        }
        found.upstreams = list.to_vec();
        Ok(())
    }

    async fn certificates(&self) -> Result<Vec<CertificateStatus>, EdgeError> {
        let Some(state) = self.served.lock().await.clone() else {
            return Ok(Vec::new());
        };
        let (acme, provided) = tls_hosts(&state);
        let mut out = Vec::new();
        for host in acme {
            let found = self.obtained(&host).await;
            let valid = found.as_ref().and_then(|(chain, _)| validity(chain));
            out.push(CertificateStatus {
                state: if valid.is_some() { "issued" } else { "pending" }.into(),
                not_after: valid.as_ref().map(|v| v.0),
                issuer: valid.and_then(|v| v.1),
                detail: None,
                host,
            });
        }
        for (host, chain) in provided {
            let valid = validity(&chain);
            out.push(CertificateStatus {
                host,
                state: "provided".into(),
                not_after: valid.as_ref().map(|v| v.0),
                issuer: valid.and_then(|v| v.1),
                detail: None,
            });
        }
        out.sort_by(|a, b| a.host.cmp(&b.host));
        Ok(out)
    }

    async fn issued(&self) -> Result<Vec<IssuedCertificate>, EdgeError> {
        let Some(state) = self.served.lock().await.clone() else {
            return Ok(Vec::new());
        };
        let (acme, _) = tls_hosts(&state);
        let mut reported = self.reported.lock().await;
        let mut out = Vec::new();
        for host in acme {
            let Some((chain_pem, key_pem)) = self.obtained(&host).await else {
                continue;
            };
            if reported.get(&host) == Some(&chain_pem) {
                continue;
            }
            reported.insert(host.clone(), chain_pem.clone());
            out.push(IssuedCertificate {
                host,
                chain_pem,
                key_pem,
            });
        }
        Ok(out)
    }

    async fn holding(&self, host: &str) -> Option<i64> {
        let (chain, _) = self.obtained(host).await?;
        validity(&chain).map(|v| v.0)
    }

    /// Writes each certificate into Caddy's storage under the ACME issuer `settings` name, as
    /// Caddy would have after obtaining it: Caddy serves it when the host is next applied and
    /// renews it at two-thirds of its life (a certificate loaded through the configuration would
    /// never be renewed).
    async fn adopt(
        &self,
        settings: &EdgeSettings,
        certificates: &[IssuedCertificate],
    ) -> Result<(), EdgeError> {
        if certificates.is_empty() {
            return Ok(());
        }
        let Some(data) = &self.layout.data_dir else {
            return Err(EdgeError::Failed(
                "the agent does not know where Caddy keeps its certificates".into(),
            ));
        };
        let directory = settings
            .acme
            .as_ref()
            .map_or(crate::LETS_ENCRYPT, |a| a.directory.as_str());
        let issuer = data.join("caddy/certificates").join(issuer_key(directory));
        let mut reported = self.reported.lock().await;
        for c in certificates {
            store(&issuer, c)
                .await
                .map_err(|e| EdgeError::Failed(format!("{}: {e}", issuer.display())))?;
            // What One gave back is not reported back to it.
            reported.insert(c.host.clone(), c.chain_pem.clone());
        }
        Ok(())
    }

    async fn ensure(&self) -> Result<(), EdgeError> {
        let Some(state) = self.served.lock().await.clone() else {
            return Ok(());
        };
        let (status, body) = self
            .admin
            .call("GET", "/config/apps", None)
            .await
            .map_err(EdgeError::Unavailable)?;
        // A restarted Caddy runs its bootstrap configuration, which has no apps.
        if status == 200 && body.trim() != "null" {
            return Ok(());
        }
        let config = self.config(&state).await?;
        self.load(&config).await
    }

    async fn served(&self) -> Option<EdgeState> {
        self.served.lock().await.clone()
    }

    async fn in_flight(&self) -> Result<Vec<UpstreamLoad>, EdgeError> {
        let (status, body) = self
            .admin
            .call("GET", "/reverse_proxy/upstreams", None)
            .await
            .map_err(EdgeError::Unavailable)?;
        if status != 200 {
            return Err(EdgeError::Failed(format!(
                "the upstream status answered {status}: {body}"
            )));
        }
        let listed: Vec<Value> = serde_json::from_str(&body)
            .map_err(|e| EdgeError::Failed(format!("the upstream status: {e}")))?;
        let mut out: Vec<UpstreamLoad> = listed
            .iter()
            .filter_map(|u| {
                Some(UpstreamLoad {
                    address: u["address"].as_str()?.to_owned(),
                    in_flight: u["num_requests"].as_u64().unwrap_or(0),
                    fails: u["fails"].as_u64().unwrap_or(0),
                })
            })
            .collect();
        out.sort_by(|a, b| a.address.cmp(&b.address));
        Ok(out)
    }
}

/// Caddy's admin API on its unix socket (decision 1, A-H06-6).
#[cfg(unix)]
pub struct UnixAdmin {
    socket: PathBuf,
}

#[cfg(unix)]
impl UnixAdmin {
    /// The admin API listening on `socket`.
    #[must_use]
    pub const fn new(socket: PathBuf) -> Self {
        Self { socket }
    }
}

#[cfg(unix)]
#[async_trait]
impl Admin for UnixAdmin {
    async fn call(
        &self,
        method: &str,
        path: &str,
        body: Option<&Value>,
    ) -> Result<(u16, String), String> {
        use http_body_util::{BodyExt as _, Full};
        use hyper::body::Bytes;

        let stream = tokio::net::UnixStream::connect(&self.socket)
            .await
            .map_err(|e| format!("{}: {e}", self.socket.display()))?;
        let (mut sender, connection) =
            hyper::client::conn::http1::handshake(hyper_util::rt::TokioIo::new(stream))
                .await
                .map_err(|e| e.to_string())?;
        tokio::spawn(connection);
        let bytes = match body {
            Some(b) => serde_json::to_vec(b).map_err(|e| e.to_string())?,
            None => Vec::new(),
        };
        // Caddy accepts these Host values on a unix socket; `localhost` is refused.
        let request = hyper::Request::builder()
            .method(method)
            .uri(path)
            .header("host", "127.0.0.1")
            .header("content-type", "application/json")
            .body(Full::new(Bytes::from(bytes)))
            .map_err(|e| e.to_string())?;
        let response = sender
            .send_request(request)
            .await
            .map_err(|e| e.to_string())?;
        let status = response.status().as_u16();
        let body = response
            .into_body()
            .collect()
            .await
            .map_err(|e| e.to_string())?
            .to_bytes();
        Ok((status, String::from_utf8_lossy(&body).into_owned()))
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::{Arc, Mutex, PoisonError};

    use async_trait::async_trait;
    use ever_one_edge_api::{
        EdgeError, EdgeProvider, EdgeState, HttpRoute, RateLimit, Tls, Upstream,
    };
    use serde_json::Value;

    use super::{Admin, CaddyEdge, Layout};

    /// An admin API that records the calls and answers from a script.
    #[derive(Default)]
    struct Recorder {
        calls: Mutex<Vec<(String, String, Option<Value>)>>,
        apps: Mutex<String>,
        down: Mutex<bool>,
    }

    #[async_trait]
    impl Admin for Recorder {
        async fn call(
            &self,
            method: &str,
            path: &str,
            body: Option<&Value>,
        ) -> Result<(u16, String), String> {
            if *self.down.lock().unwrap_or_else(PoisonError::into_inner) {
                return Err("connection refused".into());
            }
            self.calls
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push((method.into(), path.into(), body.cloned()));
            if path == "/config/apps" {
                return Ok((
                    200,
                    self.apps
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .clone(),
                ));
            }
            if path == "/reverse_proxy/upstreams" {
                return Ok((
                    200,
                    r#"[{"address":"10.0.0.3:8080","num_requests":2,"fails":0},
                        {"address":"10.0.0.2:8080","num_requests":0,"fails":1}]"#
                        .into(),
                ));
            }
            Ok((200, String::new()))
        }
    }

    fn up(address: &str) -> Upstream {
        Upstream {
            process: "res_a/web".into(),
            port: 8080,
            address: Some(address.into()),
        }
    }

    fn state(generation: u64) -> EdgeState {
        let mut r = HttpRoute::new("web/http", &["web.test"], vec![up("10.0.0.2:8080")]);
        r.tls = Tls::None;
        EdgeState {
            generation,
            http_routes: vec![r],
            ..EdgeState::default()
        }
    }

    fn edge(admin: Arc<Recorder>) -> CaddyEdge {
        CaddyEdge::new(
            admin,
            Layout {
                run_dir: std::env::temp_dir(),
                run_dir_in_edge: "/run/ever-edge".into(),
                data_dir: Some(PathBuf::from("/nonexistent")),
            },
        )
    }

    fn calls(admin: &Recorder) -> Vec<(String, String)> {
        admin
            .calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .map(|(m, p, _)| (m.clone(), p.clone()))
            .collect()
    }

    /// A state is loaded whole once; the same generation again is a no-op, an older one stale.
    #[tokio::test]
    async fn generations_guard_the_loads() {
        let admin = Arc::new(Recorder::default());
        let edge = edge(admin.clone());
        edge.apply(&state(2)).await.unwrap();
        edge.apply(&state(2)).await.unwrap();
        assert!(matches!(
            edge.apply(&state(1)).await,
            Err(EdgeError::Stale {
                applied: 2,
                offered: 1
            })
        ));
        assert_eq!(calls(&admin), vec![("POST".into(), "/load".into())]);
        let loaded = admin.calls.lock().unwrap()[0].2.clone().unwrap();
        assert_eq!(
            loaded["admin"]["listen"], "unix//run/ever-edge/admin.sock",
            "the admin API stays on the socket after the load"
        );
        assert_eq!(edge.served().await.unwrap().generation, 2);
    }

    /// The first gateway, and none, are loaded; from one gateway to the next only the front link
    /// moves, so the callers' connections to Caddy stay as they are (decision 11).
    #[cfg(unix)]
    #[tokio::test]
    async fn a_switch_moves_the_front_link_and_loads_nothing() {
        let run = std::env::temp_dir().join(format!("ever-edge-front-{}", std::process::id()));
        std::fs::create_dir_all(&run).unwrap();
        let admin = Arc::new(Recorder::default());
        let edge = CaddyEdge::new(
            admin.clone(),
            Layout {
                run_dir: run.clone(),
                run_dir_in_edge: "/run/ever-edge".into(),
                data_dir: None,
            },
        );
        let mut served = state(1);
        served.http_routes[0].auth = ever_one_edge_api::Auth::App {
            app: "app_web".into(),
        };
        edge.apply(&served).await.unwrap();
        let link = run.join(super::FRONT_LINK);
        let at = |n: u8| format!("/run/ever-edge/gateway/apps-{n}.sock");
        // The sockets, as the gateway leaves them: the link leads there from the host too.
        std::fs::create_dir_all(run.join("gateway")).unwrap();
        for n in 1..=2 {
            std::fs::write(run.join(format!("gateway/apps-{n}.sock")), "").unwrap();
        }
        let resolves = |n: u8| {
            assert_eq!(
                std::fs::read_link(&link).unwrap(),
                PathBuf::from(format!("gateway/apps-{n}.sock"))
            );
            assert_eq!(
                std::fs::canonicalize(&link).unwrap(),
                std::fs::canonicalize(run.join(format!("gateway/apps-{n}.sock"))).unwrap()
            );
        };
        let loads = || -> Vec<String> {
            admin
                .calls
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .iter()
                .filter(|(m, p, _)| m == "POST" && p == "/load")
                .map(|(_, _, body)| serde_json::to_string(body).unwrap())
                .collect()
        };

        edge.front(Some(at(1))).await.unwrap();
        resolves(1);
        let loaded = loads();
        assert_eq!(loaded.len(), 2, "the state, then the first gateway");
        assert!(
            loaded[1].contains(r#""dial":"unix//run/ever-edge/apps.sock""#),
            "{}",
            loaded[1]
        );
        assert!(!loaded[1].contains("apps-1.sock"), "{}", loaded[1]);

        edge.front(Some(at(2))).await.unwrap();
        resolves(2);
        assert_eq!(loads().len(), 2, "a switch loads nothing");
        assert_eq!(edge.front_socket().await, Some(at(2)));

        // A socket outside the run directory is refused, and the link stays.
        for outside in [
            "/tmp/apps-3.sock",
            "/run/ever-edge/../apps-3.sock",
            "/run/ever-edge/",
        ] {
            assert!(matches!(
                edge.front(Some(outside.into())).await,
                Err(EdgeError::Unsupported(_))
            ));
            resolves(2);
        }
        assert_eq!(edge.front_socket().await, Some(at(2)));

        edge.front(None).await.unwrap();
        let loaded = loads();
        assert_eq!(loaded.len(), 3);
        assert!(
            loaded[2].contains("the app gateway is starting") && !loaded[2].contains("apps.sock"),
            "{}",
            loaded[2]
        );
        std::fs::remove_dir_all(&run).unwrap();
    }

    /// Upstreams switch with one PATCH on the route's proxy; an unknown route is refused.
    #[tokio::test]
    async fn upstreams_switch_with_one_patch() {
        let admin = Arc::new(Recorder::default());
        let edge = edge(admin.clone());
        edge.apply(&state(1)).await.unwrap();
        edge.set_upstreams("web/http", &[up("10.0.0.3:8080")])
            .await
            .unwrap();
        let (method, path, body) = admin.calls.lock().unwrap()[1].clone();
        assert_eq!(
            (method.as_str(), path.as_str()),
            ("PATCH", "/id/proxy-web-http/upstreams")
        );
        assert_eq!(
            body.unwrap(),
            serde_json::json!([{ "dial": "10.0.0.3:8080" }])
        );
        assert_eq!(
            edge.served().await.unwrap().http_routes[0].upstreams[0]
                .address
                .as_deref(),
            Some("10.0.0.3:8080")
        );
        assert!(matches!(
            edge.set_upstreams("nope/http", &[]).await,
            Err(EdgeError::NotFound(_))
        ));
    }

    /// A restarted Caddy (its bootstrap configuration has no apps) gets the served state again;
    /// a running one is left alone; a missing socket is `Unavailable`.
    #[tokio::test]
    async fn a_restarted_caddy_is_loaded_again() {
        let admin = Arc::new(Recorder::default());
        let edge = edge(admin.clone());
        edge.ensure().await.unwrap();
        assert!(calls(&admin).is_empty(), "nothing served, nothing to do");
        edge.apply(&state(1)).await.unwrap();
        *admin.apps.lock().unwrap() = "{\"http\":{}}".into();
        edge.ensure().await.unwrap();
        *admin.apps.lock().unwrap() = "null\n".into();
        edge.ensure().await.unwrap();
        let methods: Vec<String> = calls(&admin)
            .into_iter()
            .map(|(m, p)| format!("{m} {p}"))
            .collect();
        assert_eq!(
            methods,
            vec![
                "POST /load",
                "GET /config/apps",
                "GET /config/apps",
                "POST /load"
            ]
        );
        *admin.down.lock().unwrap() = true;
        assert!(matches!(
            edge.ensure().await,
            Err(EdgeError::Unavailable(_))
        ));
    }

    /// In-flight counts per upstream come from Caddy's upstream status (decision 3a).
    #[tokio::test]
    async fn in_flight_counts_come_from_the_upstream_status() {
        let edge = edge(Arc::new(Recorder::default()));
        let loads = edge.in_flight().await.unwrap();
        assert_eq!(loads.len(), 2);
        assert_eq!(loads[0].address, "10.0.0.2:8080");
        assert_eq!((loads[0].in_flight, loads[0].fails), (0, 1));
        assert_eq!(loads[1].in_flight, 2);
    }

    /// What Caddy cannot serve is refused before anything is loaded.
    #[tokio::test]
    async fn refusals_load_nothing() {
        let admin = Arc::new(Recorder::default());
        let edge = edge(admin.clone());
        let mut s = state(1);
        s.http_routes[0].rate_limit = Some(RateLimit {
            requests_per_minute: 60,
            burst: 0,
            key: "ip".into(),
        });
        assert!(matches!(
            edge.apply(&s).await,
            Err(EdgeError::Unsupported(_))
        ));
        assert_eq!(calls(&admin), Vec::<(String, String)>::new());
    }

    /// Certificate status: pending until Caddy has one on disk, then issued with its expiry.
    #[tokio::test]
    async fn certificate_status_is_read_from_the_storage() {
        let data = std::env::temp_dir().join(format!("edge-caddy-{}", std::process::id()));
        let dir = data.join("caddy/certificates/acme-test-dir/secure.test");
        std::fs::create_dir_all(&dir).unwrap();
        let admin = Arc::new(Recorder::default());
        let edge = CaddyEdge::new(
            admin,
            Layout {
                run_dir: std::env::temp_dir(),
                run_dir_in_edge: "/run/ever-edge".into(),
                data_dir: Some(data.clone()),
            },
        );
        let mut s = state(1);
        s.http_routes[0].hosts = vec!["secure.test".into()];
        s.http_routes[0].tls = Tls::Acme;
        edge.apply(&s).await.unwrap();
        let pending = edge.certificates().await.unwrap();
        assert_eq!(pending[0].state, "pending");
        assert_eq!(
            edge.issued().await.unwrap(),
            Vec::<ever_one_edge_api::IssuedCertificate>::new()
        );

        let key = rcgen::KeyPair::generate().unwrap();
        let cert = rcgen::CertificateParams::new(vec!["secure.test".to_owned()])
            .unwrap()
            .self_signed(&key)
            .unwrap();
        std::fs::write(dir.join("secure.test.crt"), cert.pem()).unwrap();
        std::fs::write(dir.join("secure.test.key"), key.serialize_pem()).unwrap();
        let issued = edge.certificates().await.unwrap();
        assert_eq!(issued[0].state, "issued");
        assert!(issued[0].not_after.unwrap() > 0);
        let once = edge.issued().await.unwrap();
        assert_eq!(once.len(), 1, "read back once (decision 10a)");
        assert!(once[0].key_pem.contains("PRIVATE KEY"));
        assert!(edge.issued().await.unwrap().is_empty(), "not twice");
        std::fs::remove_dir_all(&data).unwrap();
    }

    #[test]
    fn issuer_keys_are_the_directories_caddy_keeps_certificates_in() {
        assert_eq!(
            super::issuer_key(crate::LETS_ENCRYPT),
            "acme-v02.api.letsencrypt.org-directory"
        );
        assert_eq!(
            super::issuer_key("https://acme-staging-v02.api.letsencrypt.org/directory"),
            "acme-staging-v02.api.letsencrypt.org-directory"
        );
        assert_eq!(
            super::issuer_key("https://127.0.0.1:14000/dir"),
            "127.0.0.1-14000-dir"
        );
        assert_eq!(super::issuer_key("https://ca.test/"), "ca.test");
        assert_eq!(
            super::issuer_key("https://CA.test/acme/v2/directory?x=1"),
            "ca.test-acme-v2-directory"
        );
        assert_eq!(super::safe_key("*.Shop.test"), "wildcard_.shop.test");
    }

    #[tokio::test]
    async fn adopted_certificates_land_where_caddy_finds_them_and_are_not_reported_back() {
        let data = std::env::temp_dir().join(format!("edge-caddy-adopt-{}", std::process::id()));
        let edge = CaddyEdge::new(
            Arc::new(Recorder::default()),
            Layout {
                run_dir: std::env::temp_dir(),
                run_dir_in_edge: "/run/ever-edge".into(),
                data_dir: Some(data.clone()),
            },
        );
        assert_eq!(edge.holding("kept.test").await, None);
        let key = rcgen::KeyPair::generate().unwrap();
        let cert = rcgen::CertificateParams::new(vec!["kept.test".to_owned()])
            .unwrap()
            .self_signed(&key)
            .unwrap();
        let settings = ever_one_edge_api::EdgeSettings {
            acme: Some(ever_one_edge_api::AcmeSettings::at(
                "https://127.0.0.1:14000/dir",
            )),
            ..ever_one_edge_api::EdgeSettings::default()
        };
        edge.adopt(
            &settings,
            &[ever_one_edge_api::IssuedCertificate {
                host: "kept.test".into(),
                chain_pem: cert.pem(),
                key_pem: key.serialize_pem(),
            }],
        )
        .await
        .unwrap();
        let dir = data.join("caddy/certificates/127.0.0.1-14000-dir/kept.test");
        for file in ["kept.test.crt", "kept.test.key", "kept.test.json"] {
            assert!(dir.join(file).exists(), "{file}");
        }
        let meta: Value =
            serde_json::from_str(&std::fs::read_to_string(dir.join("kept.test.json")).unwrap())
                .unwrap();
        assert_eq!(meta["sans"], serde_json::json!(["kept.test"]));
        assert!(edge.holding("kept.test").await.unwrap() > 0);

        let mut s = state(1);
        s.http_routes[0].hosts = vec!["kept.test".into()];
        s.http_routes[0].tls = Tls::Acme;
        edge.apply(&s).await.unwrap();
        assert_eq!(edge.certificates().await.unwrap()[0].state, "issued");
        assert!(
            edge.issued().await.unwrap().is_empty(),
            "One's own certificate is not handed back to it"
        );
        std::fs::remove_dir_all(&data).unwrap();
    }
}
