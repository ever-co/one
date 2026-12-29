//! Server-owner recovery on Linux. Only a fresh kernel-authenticated
//! root connection can reopen setup. No command on this socket can read a
//! credential, choose a person, install policy or return a session.
use super::Shell;
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use ring::digest::{self, SHA256};
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, Permissions},
    io::{Error, ErrorKind, Result},
    os::unix::fs::{FileTypeExt as _, MetadataExt as _, PermissionsExt as _},
    path::Path,
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::{
    io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader},
    net::{UnixListener, UnixStream},
    time::timeout,
};
use zeroize::Zeroizing;

const READ: Duration = Duration::from_secs(2);
const ACK: &[u8] = b"recovery-opened\n";
/// The socket is in the current private generation beside the front listener.
pub const NAME: &str = "admin.sock";

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Reset {
    gateway: String,
    workspace: String,
    home: String,
    hash: [u8; 32],
}

fn refused() -> Error {
    Error::from(ErrorKind::PermissionDenied)
}

fn folder(path: &Path) -> Result<u32> {
    let dir = path.parent().ok_or_else(refused)?;
    let owner = fs::symlink_metadata(dir)?;
    if path.file_name().is_none_or(|name| name != NAME)
        || !path.is_absolute()
        || dir.canonicalize()? != dir
        || !owner.is_dir()
        || owner.mode() & 0o7777 != 0o700
    {
        return Err(refused());
    }
    Ok(owner.uid())
}

/// An operator listener tied to the lifetime of the running node.
pub struct Listener(tokio::task::JoinHandle<()>);
impl Drop for Listener {
    fn drop(&mut self) {
        self.0.abort();
    }
}

impl Listener {
    /// Open one fresh private socket. Never adopt or unlink an existing path.
    /// # Errors
    /// This is not a private enrolled node, or the socket cannot be opened.
    pub fn bind(shell: Arc<Shell>, path: &Path) -> Result<Self> {
        if shell.enrollment.get().is_none() || folder(path)? != nix::unistd::geteuid().as_raw() {
            return Err(refused());
        }
        let listener = UnixListener::bind(path)?;
        fs::set_permissions(path, Permissions::from_mode(0o600))?;
        Ok(Self(tokio::spawn(async move {
            loop {
                match listener.accept().await {
                    Ok((socket, _)) => {
                        let _ = handle(&shell, socket).await;
                    }
                    Err(_) => tokio::time::sleep(Duration::from_millis(100)).await,
                }
            }
        })))
    }
}

async fn handle(shell: &Shell, mut socket: UnixStream) -> Result<()> {
    if socket.peer_cred()?.uid() != 0 {
        return Err(refused());
    }
    let mut line = Vec::new();
    timeout(
        READ,
        BufReader::new((&mut socket).take(1025)).read_until(b'\n', &mut line),
    )
    .await??;
    if line.len() > 1024 || line.last() != Some(&b'\n') {
        return Err(refused());
    }
    let reset: Reset = serde_json::from_slice(&line).map_err(|_| refused())?;
    let node = shell.enrollment.get().ok_or_else(refused)?;
    if node.binding()["gateway"] != reset.gateway
        || node.binding()["workspace"] != reset.workspace
        || node.home != reset.home
    {
        return Err(refused());
    }
    let exclusive = timeout(Duration::from_secs(12), node.access.write()).await?;
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| refused())?;
    let at = i64::try_from(now.as_millis()).map_err(|_| refused())?;
    // The operator does not supply the time, the expiry or the audit fields.
    let result = node.reset(reset.hash, at, &format!("req_host_{at}")).await;
    shell.core().forget_sessions();
    result.map_err(|_| refused())?;
    drop(exclusive);
    timeout(READ, socket.write_all(ACK)).await??;
    Ok(())
}

/// Reopen setup as the server owner. The operator creates the invitation
/// locally. Only the hash crosses the private socket. Display the returned
/// link once at a private interactive terminal, never in a log.
/// # Errors
/// A non-root user, missing listener, wrong binding or refused transition.
pub async fn recover(
    path: &Path,
    gateway: &str,
    workspace: &str,
    home: &str,
) -> Result<Zeroizing<String>> {
    if !nix::unistd::geteuid().is_root()
        || !nix::unistd::getuid().is_root()
        || home.is_empty()
        || !home
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, b'.' | b'-'))
    {
        return Err(refused());
    }
    let uid = folder(path)?;
    let meta = fs::symlink_metadata(path)?;
    if meta.uid() != uid || !meta.file_type().is_socket() || meta.mode() & 0o7777 != 0o600 {
        return Err(refused());
    }
    let mut socket = timeout(READ, UnixStream::connect(path)).await??;
    if socket.peer_cred()?.uid() != uid {
        return Err(refused());
    }
    let random = Zeroizing::new(ever_one_crypto::random_key().map_err(|_| refused())?);
    let code = Zeroizing::new(URL_SAFE_NO_PAD.encode(random.as_bytes()));
    let hash = digest::digest(&SHA256, code.as_bytes())
        .as_ref()
        .try_into()
        .map_err(|_| refused())?;
    let reset = Reset {
        gateway: gateway.into(),
        workspace: workspace.into(),
        home: home.into(),
        hash,
    };
    let mut bytes = serde_json::to_vec(&reset).map_err(|_| refused())?;
    bytes.push(b'\n');
    timeout(READ, socket.write_all(&bytes)).await??;
    let mut answer = [0u8; ACK.len()];
    timeout(Duration::from_secs(25), socket.read_exact(&mut answer)).await??;
    if answer != ACK {
        return Err(refused());
    }
    Ok(Zeroizing::new(ever_one_app_gateway_core::claim_link(
        home, &code,
    )))
}
