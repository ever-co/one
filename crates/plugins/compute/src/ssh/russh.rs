//! The real SSH client: `russh` (Apache-2.0), Ed25519 and ECDSA keys, `ring` for its crypto.

use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use russh::ChannelMsg;
use russh::client::{self, Handle};
use russh::keys::{HashAlg, PrivateKey, PrivateKeyWithHashAlg, PublicKeyOrCertificate};

use super::{Client, Key, Output, Pin, Session, SshError, Target};

const MAX_STDOUT: usize = 1 << 20;
const MAX_STDERR: usize = 64 << 10;
/// Opening a session, the host key check and authentication included (plan §3: 20 s).
const CONNECT_WITHIN: Duration = Duration::from_secs(20);

/// What the handler learnt of the host key.
#[derive(Default)]
struct Seen {
    presented: Option<String>,
    refused: Option<(String, String)>,
}

struct Handler {
    pin: Pin,
    seen: Arc<Mutex<Seen>>,
}

fn fingerprint(key: &PublicKeyOrCertificate) -> String {
    match key {
        PublicKeyOrCertificate::PublicKey { key, .. } => {
            key.fingerprint(HashAlg::Sha256).to_string()
        }
        PublicKeyOrCertificate::Certificate(cert) => {
            cert.public_key().fingerprint(HashAlg::Sha256).to_string()
        }
    }
}

impl client::Handler for Handler {
    type Error = russh::Error;

    fn check_server_key(
        &mut self,
        server_public_key: &PublicKeyOrCertificate,
    ) -> impl std::future::Future<Output = Result<bool, Self::Error>> + Send {
        let presented = fingerprint(server_public_key);
        let mut seen = self.seen.lock().unwrap_or_else(PoisonError::into_inner);
        seen.presented = Some(presented.clone());
        let accepted = match &self.pin {
            Pin::FirstUse => true,
            Pin::Expect(expected) if *expected == presented => true,
            Pin::Expect(expected) => {
                // Refused before authenticating: the key is never offered to a stranger.
                seen.refused = Some((expected.clone(), presented));
                false
            }
        };
        std::future::ready(Ok(accepted))
    }
}

fn unreachable(e: impl std::fmt::Display) -> SshError {
    SshError::Unreachable(e.to_string())
}

fn config() -> Arc<client::Config> {
    Arc::new(client::Config {
        inactivity_timeout: Some(Duration::from_secs(120)),
        nodelay: true,
        ..client::Config::default()
    })
}

/// Opens and authenticates one hop.
async fn hop<S>(
    stream: Option<S>,
    target: &Target,
    key: &Arc<PrivateKey>,
    pin: &Pin,
) -> Result<(Handle<Handler>, String), SshError>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let seen = Arc::new(Mutex::new(Seen::default()));
    let handler = Handler {
        pin: pin.clone(),
        seen: seen.clone(),
    };
    let connecting = async {
        match stream {
            Some(stream) => client::connect_stream(config(), stream, handler).await,
            None => client::connect(config(), (target.host.as_str(), target.port), handler).await,
        }
    };
    let connected = tokio::time::timeout(CONNECT_WITHIN, connecting)
        .await
        .map_err(|_| SshError::TimedOut(format!("connecting to {}", target.host)))?;
    let refused = seen
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .refused
        .take();
    if let Some((expected, presented)) = refused {
        return Err(SshError::HostKeyChanged {
            expected,
            presented,
        });
    }
    let mut handle = connected.map_err(unreachable)?;
    let presented = seen
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .presented
        .clone()
        .unwrap_or_default();
    let hash = handle
        .best_supported_rsa_hash()
        .await
        .map_err(unreachable)?
        .flatten();
    let auth = tokio::time::timeout(
        CONNECT_WITHIN,
        handle.authenticate_publickey(&target.user, PrivateKeyWithHashAlg::new(key.clone(), hash)),
    )
    .await
    .map_err(|_| SshError::TimedOut("authenticating".into()))?
    .map_err(unreachable)?;
    if !auth.success() {
        return Err(SshError::AuthRefused(target.user.clone()));
    }
    Ok((handle, presented))
}

/// The real client.
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct Russh;

struct Open {
    handle: Handle<Handler>,
    jump: Option<Handle<Handler>>,
    host_key: String,
}

#[async_trait]
impl Client for Russh {
    async fn connect(
        &self,
        target: &Target,
        key: &Key,
        pin: &Pin,
    ) -> Result<Box<dyn Session>, SshError> {
        let key = PrivateKey::from_openssh(key.openssh.as_bytes())
            .map_err(|e| SshError::BadKey(e.to_string()))?;
        if key.is_encrypted() {
            return Err(SshError::BadKey(
                "keys protected by a passphrase are not supported".into(),
            ));
        }
        let key = Arc::new(key);
        let (handle, jump, host_key) = match &target.jump {
            None => {
                let (handle, host_key) =
                    hop::<tokio::net::TcpStream>(None, target, &key, pin).await?;
                (handle, None, host_key)
            }
            Some(jump) => {
                // The jump host's own key is trusted on first use; the target's is the pinned one.
                let (outer, _) =
                    hop::<tokio::net::TcpStream>(None, jump, &key, &Pin::FirstUse).await?;
                let channel = outer
                    .channel_open_direct_tcpip(
                        target.host.clone(),
                        u32::from(target.port),
                        "127.0.0.1",
                        0,
                    )
                    .await
                    .map_err(unreachable)?;
                let (handle, host_key) =
                    hop(Some(channel.into_stream()), target, &key, pin).await?;
                (handle, Some(outer), host_key)
            }
        };
        Ok(Box::new(Open {
            handle,
            jump,
            host_key,
        }))
    }
}

#[async_trait]
impl Session for Open {
    fn host_key(&self) -> &str {
        &self.host_key
    }

    async fn exec(
        &mut self,
        command: &'static str,
        stdin: &[u8],
        timeout: Duration,
    ) -> Result<Output, SshError> {
        let run = async {
            let mut channel = self
                .handle
                .channel_open_session()
                .await
                .map_err(unreachable)?;
            channel.exec(true, command).await.map_err(unreachable)?;
            if !stdin.is_empty() {
                channel.data(stdin).await.map_err(unreachable)?;
            }
            channel.eof().await.map_err(unreachable)?;
            let (mut stdout, mut stderr, mut status) = (Vec::new(), Vec::new(), None);
            while let Some(message) = channel.wait().await {
                match message {
                    ChannelMsg::Data { data } if stdout.len() < MAX_STDOUT => {
                        stdout.extend_from_slice(&data);
                    }
                    ChannelMsg::ExtendedData { data, .. } if stderr.len() < MAX_STDERR => {
                        stderr.extend_from_slice(&data);
                    }
                    ChannelMsg::ExitStatus { exit_status } => status = Some(exit_status),
                    _ => {}
                }
            }
            stdout.truncate(MAX_STDOUT);
            stderr.truncate(MAX_STDERR);
            Ok(Output {
                status,
                stdout: String::from_utf8_lossy(&stdout).into_owned(),
                stderr: String::from_utf8_lossy(&stderr).into_owned(),
            })
        };
        tokio::time::timeout(timeout, run)
            .await
            .map_err(|_| SshError::TimedOut("a remote command".into()))?
    }

    async fn close(self: Box<Self>) {
        let _ = self
            .handle
            .disconnect(russh::Disconnect::ByApplication, "", "en")
            .await;
        if let Some(jump) = self.jump {
            let _ = jump
                .disconnect(russh::Disconnect::ByApplication, "", "en")
                .await;
        }
    }
}
