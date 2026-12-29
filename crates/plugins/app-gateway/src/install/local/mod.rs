//! A manually provisioned, single-user Linux node. Everything is local,
//! including the privately forwarded control link, both Caddy listeners and
//! the optional approved App. No port, shell, service manager or remote
//! release selection. The administrator supplies the pinned binaries, a
//! dedicated 0700 directory and an isolated unprivileged service account.
//! Remote node installation requires the release verifier in the node agent.
//!
//! Register the same `Arc<LocalNode>` as the node host and the node proof
//! provider. Call [`LocalNode::resume`] after restarting the supervisor and
//! [`LocalNode::shutdown`] before stopping it.

mod disk;
mod process;
#[cfg(test)]
mod tests;

use async_trait::async_trait;
use ever_one_app_gateway_api::{
    Form, GatewayHost, GatewayWish, HostState, HostStep, PlanAction, PlanLine,
};
use ever_one_core::{OneError, WorkspaceId};
use ever_one_crypto::es256::Es256PublicKey;
use serde_json::json;
use std::{path::PathBuf, sync::Arc};
use tokio::sync::Mutex;

use super::{ClaimState, NodeProofs, NodeReceipt, Request};
use process::Running;

type Result<T> = std::result::Result<T, OneError>;

/// An administrator-authorized application, reachable exclusively over a
/// Unix socket in this service account's private directory.
#[derive(Clone)]
pub struct AppSocket {
    /// An exact `app_…` route emitted by the gateway.
    pub route: String,
    /// Host of that one private App.
    pub host: String,
    /// Absolute, private upstream socket.
    pub path: PathBuf,
}

/// Local administrator input only. These are never fields in an install API.
#[derive(Clone)]
pub struct Config {
    /// Workspace which owns this node.
    pub workspace: WorkspaceId,
    /// The registered target.
    pub target: String,
    /// The approved gateway id.
    pub gateway: String,
    /// Gateway home without a port.
    pub home_host: String,
    /// Pinned control plane installation id.
    pub owner: String,
    /// Path to the administrator-installed gateway executable.
    pub program: PathBuf,
    /// SHA-256 of those exact bytes, prefixed with `sha256:`.
    pub digest: String,
    /// Path to the administrator-installed Caddy binary.
    pub caddy: PathBuf,
    /// SHA-256 of Caddy, prefixed with `sha256:`.
    pub caddy_digest: String,
    /// Dedicated, existing, owner-only directory.
    pub state: PathBuf,
    /// Already provisioned, private control link listener.
    pub link: PathBuf,
    /// The exact HTTPS origin authenticated by the control plane.
    pub audience: String,
    /// Optional approved upstream for this node's private App.
    pub app: Option<AppSocket>,
}

fn refused() -> OneError {
    OneError::conflict("private gateway configuration or enrollment changed")
}
fn unavailable() -> OneError {
    OneError::internal("private gateway host unavailable")
}
fn io(_: std::io::Error) -> OneError {
    unavailable()
}

impl Config {
    fn request(&self) -> Request {
        Request {
            actor: "local".into(),
            workspace: self.workspace,
            target: self.target.clone(),
            gateway: self.gateway.clone(),
            home_host: self.home_host.clone(),
            digest: self.digest.clone(),
        }
    }

    fn accepts(&self, wish: &GatewayWish) -> Result<()> {
        let key = Es256PublicKey::from_jwk(&wish.policy_key).ok_or_else(refused)?;
        if *wish != self.request().wish(&key) {
            return Err(refused());
        }
        Ok(())
    }

    fn valid(&self) -> bool {
        let host = |name: &str| {
            Request {
                home_host: name.to_owned(),
                ..self.request()
            }
            .valid()
        };
        self.request().valid()
            && super::id(&self.owner, "cp_")
            && Request {
                digest: self.caddy_digest.clone(),
                ..self.request()
            }
            .valid()
            && self.audience.strip_prefix("https://").is_some_and(host)
            && self.program != self.caddy
            && self.app.as_ref().is_none_or(|app| {
                host(&app.host)
                    && app.host != self.home_host
                    && super::id(&app.route, "app_")
                    && app.path != self.link
            })
    }
}

/// One local supervisor owns exactly one immutable gateway binding.
pub struct LocalNode {
    config: Config,
    running: Mutex<Option<Running>>,
}

impl LocalNode {
    /// Validate public configuration. Plan and start verify the actual files.
    /// # Errors
    /// Invalid authority, pins, hostnames or elevated user.
    pub fn new(config: Config) -> Result<Arc<Self>> {
        if nix::unistd::geteuid().is_root() || !config.valid() {
            return Err(refused());
        }
        Ok(Arc::new(Self {
            config,
            running: Mutex::new(None),
        }))
    }

    /// The private outer listener for this generation, never a TCP port.
    pub async fn entry(&self) -> Option<PathBuf> {
        self.running.lock().await.as_ref().map(|r| r.entry.clone())
    }

    /// Current server-owner socket. Only the host's root user can request
    /// a reset. The One installer and this unprivileged supervisor cannot.
    pub async fn recovery_socket(&self) -> Option<PathBuf> {
        self.entry().await.map(|p| p.with_file_name("admin.sock"))
    }

    /// Stop and reap only this supervisor's children. Keep identity and store.
    pub async fn shutdown(&self) {
        let mut slot = self.running.lock().await;
        if let Some(running) = slot.take() {
            running.stop().await;
        }
    }

    /// Reopen the last accepted binding without asking One for a new one.
    /// # Errors
    /// Missing setup, changed pins, unavailable dependency or startup failure.
    pub async fn resume(&self) -> Result<HostState> {
        let config = self.config.clone();
        let wish = tokio::task::spawn_blocking(move || disk::wanted(&config))
            .await
            .map_err(|_| unavailable())??;
        self.apply(&wish, HostStep::Start).await
    }

    async fn inspect(&self, slot: &mut Option<Running>) -> Result<HostState> {
        if slot.as_mut().is_some_and(Running::exited)
            && let Some(old) = slot.take()
        {
            old.stop().await;
        }
        if let Some(running) = slot.as_mut() {
            running.health(&self.config).await?;
            return Ok(HostState {
                serving: Some(self.config.digest.clone()),
                healthy: true,
                private_network: true,
                ..HostState::default()
            });
        }
        Ok(HostState::default())
    }

    async fn evidence(
        &self,
        wish: &GatewayWish,
        owner: &str,
        command: &serde_json::Value,
    ) -> Result<Option<NodeReceipt>> {
        self.config.accepts(wish)?;
        if self.config.owner != owner {
            return Err(refused());
        }
        let mut slot = self.running.lock().await;
        self.inspect(&mut slot).await?;
        let Some(running) = slot.as_mut() else {
            return Ok(None);
        };
        if running.wish != *wish {
            return Err(refused());
        }
        running.exchange(&self.config, command).await.map(Some)
    }
}

#[async_trait]
impl GatewayHost for LocalNode {
    fn kind(&self) -> &'static str {
        "node"
    }
    fn forms(&self) -> &'static [Form] {
        &[Form::Server]
    }
    async fn plan(&self, wish: &GatewayWish) -> Result<Vec<PlanLine>> {
        self.config.accepts(wish)?;
        let config = self.config.clone();
        let wish = wish.clone();
        let exists = tokio::task::spawn_blocking(move || disk::plan(&config, &wish))
            .await
            .map_err(|_| unavailable())??;
        Ok(vec![PlanLine {
            what: "Private node store, gateway and Caddy sockets".into(),
            action: if exists {
                PlanAction::Keep
            } else {
                PlanAction::Create
            },
            note: Some("Only this node's service account can reach these sockets.".into()),
        }])
    }

    async fn apply(&self, wish: &GatewayWish, step: HostStep) -> Result<HostState> {
        self.config.accepts(wish)?;
        if !matches!(step, HostStep::Resources | HostStep::Start) {
            return Err(refused());
        }
        let mut slot = self.running.lock().await;
        let current = self.inspect(&mut slot).await?;
        if let Some(running) = slot.as_ref() {
            if running.wish != *wish {
                return Err(refused());
            }
            return Ok(current);
        }
        let config = self.config.clone();
        let desired = wish.clone();
        let prepared = tokio::task::spawn_blocking(move || disk::prepare(&config, &desired, step))
            .await
            .map_err(|_| unavailable())??;
        if let Some(prepared) = prepared {
            *slot = Some(Running::start(&self.config, wish, prepared).await?);
        }
        self.inspect(&mut slot).await
    }

    async fn look(&self, workspace: WorkspaceId, gateway: &str) -> Result<HostState> {
        if self.config.workspace != workspace || self.config.gateway != gateway {
            return Err(refused());
        }
        self.inspect(&mut *self.running.lock().await).await
    }
    async fn reset_first_admin(&self, _: WorkspaceId, _: &str, _: [u8; 32]) -> Result<()> {
        Err(OneError::forbidden(
            "administrator recovery is local to the node",
        ))
    }
}

#[async_trait]
impl NodeProofs for LocalNode {
    async fn observe(&self, wish: &GatewayWish, owner: &str) -> Result<Option<NodeReceipt>> {
        self.evidence(wish, owner, &json!({"op":"observe"})).await
    }
    async fn arm_first(
        &self,
        wish: &GatewayWish,
        owner: &str,
        hash: [u8; 32],
        expires_at: i64,
    ) -> Result<()> {
        let command = json!({"op":"arm","hash":hash,"expires_at":expires_at});
        let receipt = self
            .evidence(wish, owner, &command)
            .await?
            .ok_or_else(unavailable)?;
        if receipt.claim != (ClaimState::Offered { hash, expires_at }) {
            return Err(refused());
        }
        Ok(())
    }
}
