//! An SSH server in the test process (russh's server half), standing in for a host: it accepts
//! one authorised key, records every command it is asked to run with its standard input, and
//! answers from a script. It is how the client's host-key pinning (A-H04-4), its jump-host path
//! and the "commands are frozen literals" rule (A-H04-14) are proven without a network or Docker;
//! the node sandbox proves the same against real sshd.

#![allow(
    unreachable_pub,
    reason = "public through `ssh_standin` under the `standin` feature"
)]

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use russh::keys::{HashAlg, PrivateKey, PublicKey};
use russh::server::{Auth, Handler, Msg, Server as _, Session};
use russh::{Channel, ChannelId};

/// One command as the server received it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ran {
    /// The command line exactly as sent.
    pub command: String,
    /// What arrived on its standard input.
    pub stdin: Vec<u8>,
}

/// How the fake host answers a command: exit status, stdout.
pub type Answer = Arc<dyn Fn(&str, &[u8]) -> (u32, String) + Send + Sync>;

/// The test server's shared state.
#[derive(Clone)]
#[allow(clippy::struct_field_names, reason = "the host's own key")]
pub struct Host {
    /// The host key it presents.
    pub host_key: Arc<PrivateKey>,
    /// The keys that may log in (its `authorized_keys`).
    pub authorized: Arc<Mutex<Vec<PublicKey>>>,
    /// A key it is told to add cannot log in (a broken `authorized_keys`).
    pub refuses_new_keys: Arc<AtomicBool>,
    /// Every command it ran, in order.
    pub ran: Arc<Mutex<Vec<Ran>>>,
    /// How it answers a command.
    pub answer: Answer,
    /// The addresses its direct-tcpip channels were opened to (the jump-host path).
    pub forwarded: Arc<Mutex<Vec<(String, u32)>>>,
}

impl Host {
    /// A host with a fresh Ed25519 host key and no authorised key.
    #[must_use]
    pub fn new(answer: Answer) -> Self {
        Self {
            host_key: Arc::new(crate::ssh_keys::ed25519("test host")),
            authorized: Arc::default(),
            refuses_new_keys: Arc::default(),
            ran: Arc::default(),
            answer,
            forwarded: Arc::default(),
        }
    }

    /// Its host key's fingerprint (`SHA256:…`).
    #[must_use]
    pub fn fingerprint(&self) -> String {
        self.host_key
            .public_key()
            .fingerprint(HashAlg::Sha256)
            .to_string()
    }

    /// What it ran so far.
    #[must_use]
    pub fn ran(&self) -> Vec<Ran> {
        self.ran
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Serves on a fresh local port; returns it.
    ///
    /// # Errors
    /// When no local port can be bound.
    pub async fn serve(&self) -> std::io::Result<SocketAddr> {
        let config = Arc::new(russh::server::Config {
            keys: vec![(*self.host_key).clone()],
            auth_rejection_time: std::time::Duration::from_millis(10),
            auth_rejection_time_initial: Some(std::time::Duration::ZERO),
            ..russh::server::Config::default()
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let mut server = Factory(self.clone());
        tokio::spawn(async move {
            let _ = server.run_on_socket(config, &listener).await;
        });
        Ok(addr)
    }
}

struct Factory(Host);

impl russh::server::Server for Factory {
    type Handler = Conn;
    fn new_client(&mut self, _: Option<SocketAddr>) -> Conn {
        Conn {
            host: self.0.clone(),
            pending: HashMap::new(),
        }
    }
}

struct Conn {
    host: Host,
    /// Commands waiting for the end of their input: channel → (command, stdin so far).
    pending: HashMap<ChannelId, (String, Vec<u8>)>,
}

impl Handler for Conn {
    type Error = russh::Error;

    fn auth_publickey(
        &mut self,
        _user: &str,
        key: russh::server::VerifiedPublicKey<'_>,
    ) -> impl std::future::Future<Output = Result<Auth, Self::Error>> + Send {
        let ok = self
            .host
            .authorized
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .any(|k| k.key_data() == key.public_key.key_data());
        std::future::ready(Ok(if ok { Auth::Accept } else { Auth::reject() }))
    }

    async fn channel_open_session(
        &mut self,
        _channel: Channel<Msg>,
        reply: russh::server::ChannelOpenHandle,
        _session: &mut Session,
    ) -> Result<(), Self::Error> {
        reply.accept().await;
        Ok(())
    }

    /// The jump-host path: a direct-tcpip channel is piped to the address it names.
    async fn channel_open_direct_tcpip(
        &mut self,
        channel: Channel<Msg>,
        host_to_connect: &str,
        port_to_connect: u32,
        _originator_address: &str,
        _originator_port: u32,
        reply: russh::server::ChannelOpenHandle,
        _session: &mut Session,
    ) -> Result<(), Self::Error> {
        self.host
            .forwarded
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((host_to_connect.to_owned(), port_to_connect));
        let address = format!("{host_to_connect}:{port_to_connect}");
        reply.accept().await;
        tokio::spawn(async move {
            if let Ok(mut tcp) = tokio::net::TcpStream::connect(address).await {
                let mut stream = channel.into_stream();
                let _ = tokio::io::copy_bidirectional(&mut stream, &mut tcp).await;
            }
        });
        Ok(())
    }

    fn exec_request(
        &mut self,
        channel: ChannelId,
        data: &[u8],
        session: &mut Session,
    ) -> impl std::future::Future<Output = Result<(), Self::Error>> + Send {
        self.pending.insert(
            channel,
            (String::from_utf8_lossy(data).into_owned(), Vec::new()),
        );
        std::future::ready(session.channel_success(channel))
    }

    fn data(
        &mut self,
        channel: ChannelId,
        data: &[u8],
        _session: &mut Session,
    ) -> impl std::future::Future<Output = Result<(), Self::Error>> + Send {
        if let Some((_, stdin)) = self.pending.get_mut(&channel) {
            stdin.extend_from_slice(data);
        }
        std::future::ready(Ok(()))
    }

    fn channel_eof(
        &mut self,
        channel: ChannelId,
        session: &mut Session,
    ) -> impl std::future::Future<Output = Result<(), Self::Error>> + Send {
        std::future::ready(self.finish(channel, session))
    }
}

impl Conn {
    /// A command's input has ended: run it, answer, close its channel.
    fn finish(&mut self, channel: ChannelId, session: &mut Session) -> Result<(), russh::Error> {
        if let Some((command, stdin)) = self.pending.remove(&channel) {
            // `authorized_keys` as sshd keeps it: the key commands change what logs in next.
            let line = String::from_utf8_lossy(&stdin)
                .lines()
                .next()
                .unwrap_or("")
                .to_owned();
            let adds = command == super::scripts::ADD_KEY
                && !self.host.refuses_new_keys.load(Ordering::SeqCst);
            if (adds || command == super::scripts::REMOVE_KEY)
                && let Ok(key) = PublicKey::from_openssh(&line)
            {
                let mut keys = self
                    .host
                    .authorized
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                keys.retain(|k| k.key_data() != key.key_data());
                if adds {
                    keys.push(key);
                }
            }
            let (status, stdout) = (self.host.answer)(&command, &stdin);
            self.host
                .ran
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(Ran { command, stdin });
            session.data(channel, stdout.into_bytes())?;
            session.exit_status_request(channel, status)?;
            session.eof(channel)?;
            session.close(channel)?;
        }
        Ok(())
    }
}
