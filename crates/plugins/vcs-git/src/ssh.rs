//! Git over SSH (spec 029 / H08 decisions 11–13, A-H08-7).
//!
//! A connection names the server as `ssh://user@host[:port][/prefix]` or `user@host[:prefix]`
//! and holds an Ed25519 key the platform generated ([`new_key`]); a person adds its public half
//! to the server (a deploy key). The ref advertisement is read by running `git-upload-pack` on an
//! SSH channel and parsing the same pkt-lines as over HTTPS; nothing else is fetched, and the
//! control plane never runs `git`.
//!
//! **Host keys are pinned** ([`Expect`]): the published keys of github.com, gitlab.com,
//! bitbucket.org and codeberg.org are built in; any other server's key is taken on first contact
//! (or must match the one a person gave), handed back to be pinned, and from then on a server
//! presenting another key is refused with `host-key-changed` until a person accepts the new one.
//!
//! The server's address passes the same public-address rules as an `https://` one (decision 25):
//! every address the name resolves to must be public, unless private ones are allowed.

use std::net::SocketAddr;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use ever_one_core::OneError;
use ever_one_vcs_api::{Credential, HostKey, RepoRef};
use russh::client::{self, Handle};
use russh::keys::ssh_key::private::Ed25519Keypair;
use russh::keys::ssh_key::{LineEnding, PrivateKey};
use russh::keys::{HashAlg, PrivateKeyWithHashAlg, PublicKeyOrCertificate};
use russh::{ChannelMsg, Disconnect};

/// How long a connection, its handshake and the advertisement may take.
const TIMEOUT: Duration = Duration::from_secs(20);

/// A server's SSH address.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Address {
    pub(crate) user: String,
    pub(crate) host: String,
    pub(crate) port: u16,
    /// The path the repositories are under (`""`, or `/srv/git` with no trailing slash).
    pub(crate) prefix: String,
}

impl Address {
    /// `ssh://user@host[:port][/prefix]` or `user@host[:prefix]`; `None` for anything else.
    pub(crate) fn parse(base: &str) -> Option<Self> {
        let base = base.trim().trim_end_matches('/');
        if let Some(rest) = base.strip_prefix("ssh://") {
            let (authority, prefix) = match rest.find('/') {
                Some(at) => (&rest[..at], &rest[at..]),
                None => (rest, ""),
            };
            let (user, host_port) = authority.split_once('@')?;
            let (host, port) = match host_port.rsplit_once(':') {
                Some((h, p)) if !h.contains(']') || h.ends_with(']') => (h, p.parse().ok()?),
                _ => (host_port, 22),
            };
            return Self::checked(user, host.trim_matches(['[', ']']), port, prefix);
        }
        if base.contains("://") {
            return None;
        }
        // `user@host:path`, Git's scp-like form (port 22).
        let (user, rest) = base.split_once('@')?;
        let (host, prefix) = rest.split_once(':').unwrap_or((rest, ""));
        let prefix = if prefix.is_empty() || prefix.starts_with('/') {
            prefix.to_owned()
        } else {
            format!("/{prefix}")
        };
        Self::checked(user, host, 22, &prefix)
    }

    fn checked(user: &str, host: &str, port: u16, prefix: &str) -> Option<Self> {
        let fine = |s: &str| {
            !s.is_empty()
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
        };
        let prefix = prefix.trim_end_matches('/');
        let prefix_fine = prefix
            .split('/')
            .all(|s| s.is_empty() || (fine(s) && s != ".."));
        (fine(user) && (fine(host) || host.contains(':')) && port > 0 && prefix_fine).then(|| {
            Self {
                user: user.to_owned(),
                host: host.to_owned(),
                port,
                prefix: prefix.to_owned(),
            }
        })
    }

    /// The repository's path on the server.
    pub(crate) fn repo_path(&self, repo: &RepoRef) -> String {
        format!("{}/{}/{}", self.prefix, repo.owner, repo.repo)
    }

    /// The address a builder clones from.
    pub(crate) fn clone_url(&self, repo: &RepoRef) -> String {
        let host = if self.host.contains(':') {
            format!("[{}]", self.host)
        } else {
            self.host.clone()
        };
        format!(
            "ssh://{}@{host}:{}{}",
            self.user,
            self.port,
            self.repo_path(repo)
        )
    }

    /// How `known_hosts` names this server.
    pub(crate) fn known_hosts_name(&self) -> String {
        if self.port == 22 {
            self.host.clone()
        } else {
            format!("[{}]:{}", self.host, self.port)
        }
    }
}

/// The SHA-256 fingerprints a host publishes for its keys (decision 12), when it is one of
/// those built in.
pub(crate) fn builtin_pins(host: &str) -> Option<&'static [&'static str]> {
    match host.to_ascii_lowercase().as_str() {
        "github.com" | "ssh.github.com" => Some(&[
            "SHA256:+DiY3wvvV6TuJJhbpZisF/zLDA0zPMSvHdkr4UvCOqU",
            "SHA256:p2QAMXNIC1TJYWeIOttrVc98/R1BUFWu3/LiyKgUfQM",
            "SHA256:uNiVztksCsDhcc0u9e8BujQXVUpKZIDTMczCvj3tD2s",
        ]),
        "gitlab.com" | "altssh.gitlab.com" => Some(&[
            "SHA256:eUXGGm1YGsMAS7vkcx6JOJdOGHPem5gQp4taiCfCLB8",
            "SHA256:HbW3g8zUjNSksFbqTiUWPWg2Bq1x8xdGUrliXFzSnUw",
            "SHA256:ROQFvPThGrW4RuWLoL9tq9I9zJ42fK4XywyRtbOz/EQ",
        ]),
        "bitbucket.org" | "ssh.bitbucket.org" | "altssh.bitbucket.org" => Some(&[
            "SHA256:ybgmFkzwOSotHTHLJgHO0QN8L0xErw6vd0VhFA9m3SM",
            "SHA256:FC73VB6C4OQLSCrjEayhMp9UMxS97caD/Yyi2bhW/J0",
            "SHA256:46OSHA1Rmj8E8ERTC6xkNcmGOw9oFxYr0WF6zWW8l1E",
        ]),
        "codeberg.org" => Some(&[
            "SHA256:mIlxA9k46MmM6qdJOdMnAQpzGxF4WIVVL+fj+wZbw0g",
            "SHA256:T9FYDEHELhVkulEKKwge5aVhVTbqCW0MIRwAfpARs/E",
            "SHA256:6QQmYi4ppFS4/+zSZ5S4IU+4sa6rwvQ4PbhCtPEBekQ",
        ]),
        _ => None,
    }
}

/// Which host key the server must present.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Expect {
    /// One of a host's published keys.
    Builtin(&'static [&'static str]),
    /// The key pinned on the connection (or given by a person): its fingerprint.
    Pinned(String),
    /// None yet: the first contact pins what the server presents.
    FirstContact,
}

impl Expect {
    /// What `addr` must present, given the connection's pinned key or fingerprint (`SourceCx`'s
    /// `host_key`: an OpenSSH key line or a `SHA256:` fingerprint).
    pub(crate) fn of(addr: &Address, pinned: Option<&str>) -> Result<Self, OneError> {
        if let Some(pins) = builtin_pins(&addr.host) {
            return Ok(Self::Builtin(pins));
        }
        match pinned.map(str::trim).filter(|p| !p.is_empty()) {
            None => Ok(Self::FirstContact),
            Some(p) if p.starts_with("SHA256:") => Ok(Self::Pinned(p.to_owned())),
            Some(line) => russh::keys::PublicKey::from_openssh(line)
                .map(|k| Self::Pinned(k.fingerprint(HashAlg::Sha256).to_string()))
                .map_err(|_| {
                    OneError::invalid(
                        "invalid-host-key: give the server's host key as `SHA256:…` or a `ssh-ed25519 AAAA…` line",
                    )
                }),
        }
    }

    fn accepts(&self, fingerprint: &str) -> bool {
        match self {
            Self::Builtin(pins) => pins.contains(&fingerprint),
            Self::Pinned(want) => want == fingerprint,
            Self::FirstContact => true,
        }
    }
}

/// The client side of one connection: checks the server's key and remembers it.
struct Client {
    expect: Expect,
    seen: Arc<Mutex<Option<HostKey>>>,
}

impl client::Handler for Client {
    type Error = russh::Error;

    #[allow(
        clippy::unused_async_trait_impl,
        reason = "the trait's method is a future"
    )]
    async fn check_server_key(
        &mut self,
        server_public_key: &PublicKeyOrCertificate,
    ) -> Result<bool, Self::Error> {
        // Host certificates are not trusted here: a pinned key is.
        let PublicKeyOrCertificate::PublicKey { key, .. } = server_public_key else {
            return Ok(false);
        };
        let fingerprint = key.fingerprint(HashAlg::Sha256).to_string();
        let line = key.to_openssh().map_err(|_| russh::Error::UnknownKey)?;
        let accepted = self.expect.accepts(&fingerprint);
        *self.seen.lock().unwrap_or_else(PoisonError::into_inner) = Some(HostKey {
            key: line,
            fingerprint,
        });
        Ok(accepted)
    }
}

fn upstream(why: impl std::fmt::Display) -> OneError {
    OneError::Upstream {
        service: "git-ssh".into(),
        message: why.to_string(),
    }
}

/// The server's addresses, all public unless private ones are allowed (decision 25), and never
/// link-local or a cloud metadata address, even then.
async fn resolve(addr: &Address, allow_private: bool) -> Result<Vec<SocketAddr>, OneError> {
    let found: Vec<SocketAddr> = tokio::time::timeout(
        TIMEOUT,
        tokio::net::lookup_host((addr.host.as_str(), addr.port)),
    )
    .await
    .map_err(|_| upstream("resolving the server timed out"))?
    .map_err(|e| upstream(format!("the server's name does not resolve: {e}")))?
    .collect();
    if found.is_empty() {
        return Err(upstream("the server's name resolves to nothing"));
    }
    if found
        .iter()
        .any(|a| ever_one_outbound::public::is_barred(a.ip(), allow_private))
    {
        return Err(OneError::invalid(
            "network-refused: the Git address is refused: it resolves to a private, loopback, link-local or cloud metadata address",
        ));
    }
    Ok(found)
}

/// A connected, host-checked session and the key the server presented.
pub(crate) struct Session {
    handle: Handle<Client>,
    pub(crate) host_key: HostKey,
}

/// Connects to `addr` and checks its host key against `expect`.
///
/// # Errors
/// `network-refused` for a private address on a hosted installation; `host-key-changed`
/// (a conflict) when the server presents another key than the pinned one; the network's.
pub(crate) async fn connect(
    addr: &Address,
    expect: Expect,
    allow_private: bool,
) -> Result<Session, OneError> {
    let targets = resolve(addr, allow_private).await?;
    let seen = Arc::new(Mutex::new(None));
    let handler = Client {
        expect: expect.clone(),
        seen: seen.clone(),
    };
    let config = Arc::new(client::Config {
        inactivity_timeout: Some(TIMEOUT),
        ..client::Config::default()
    });
    let connected = tokio::time::timeout(
        TIMEOUT,
        client::connect(config, targets.as_slice(), handler),
    )
    .await;
    let observed = seen.lock().unwrap_or_else(PoisonError::into_inner).clone();
    let handle = match connected {
        Err(_) => return Err(upstream("the SSH handshake timed out")),
        Ok(Ok(handle)) => handle,
        Ok(Err(e)) => {
            return Err(match observed {
                Some(key) if !expect.accepts(&key.fingerprint) => OneError::Conflict(format!(
                    "host-key-changed: {} presents the host key {}, not the one pinned on this connection; a person who checked it with the server's administrator accepts it (sources.accept_host_key)",
                    addr.host, key.fingerprint
                )),
                _ => upstream(format!("the SSH connection failed: {e}")),
            });
        }
    };
    let host_key = observed.ok_or_else(|| upstream("the server presented no host key"))?;
    Ok(Session { handle, host_key })
}

/// Whether `bytes` hold a whole advertisement (pkt-lines up to the first flush after a ref).
fn complete(bytes: &[u8]) -> bool {
    let mut at = 0;
    let mut refs = false;
    while at + 4 <= bytes.len() {
        let Some(len) = std::str::from_utf8(&bytes[at..at + 4])
            .ok()
            .and_then(|h| usize::from_str_radix(h, 16).ok())
        else {
            return true;
        };
        if len == 0 {
            if refs {
                return true;
            }
            at += 4;
            continue;
        }
        if len < 4 || at + len > bytes.len() {
            return len < 4;
        }
        refs = true;
        at += len;
    }
    false
}

impl Session {
    /// The ref advertisement of the repository at `path`, authenticated as `user` with
    /// `private_key` (OpenSSH format); `None` when the server has no such repository.
    ///
    /// # Errors
    /// `needs-credential` when the server refuses the key; the network's.
    pub(crate) async fn advertisement(
        &mut self,
        user: &str,
        private_key: &str,
        path: &str,
        max: usize,
    ) -> Result<Option<Vec<u8>>, OneError> {
        let key = PrivateKey::from_openssh(private_key)
            .map_err(|_| OneError::internal("the connection's SSH key does not read"))?;
        let auth = tokio::time::timeout(
            TIMEOUT,
            self.handle
                .authenticate_publickey(user, PrivateKeyWithHashAlg::new(Arc::new(key), None)),
        )
        .await
        .map_err(|_| upstream("SSH authentication timed out"))?
        .map_err(|e| upstream(format!("SSH authentication failed: {e}")))?;
        if !auth.success() {
            return Err(OneError::forbidden(
                "needs-credential: the server refused the connection's key; add its public key (shown on the connection) to the repository as a read-only deploy key",
            ));
        }
        let mut channel = self
            .handle
            .channel_open_session()
            .await
            .map_err(|e| upstream(format!("opening an SSH channel: {e}")))?;
        let quoted = path.replace('\'', "'\\''");
        channel
            .exec(true, format!("git-upload-pack '{quoted}'"))
            .await
            .map_err(|e| upstream(format!("running git-upload-pack: {e}")))?;
        let mut out = Vec::new();
        let read = async {
            while let Some(msg) = channel.wait().await {
                match msg {
                    ChannelMsg::Data { data } => {
                        out.extend_from_slice(&data);
                        if out.len() > max {
                            return Err(upstream("the ref advertisement is too large"));
                        }
                        if complete(&out) {
                            // Wanting nothing ends the exchange.
                            let _ = channel.data_bytes(b"0000".to_vec()).await;
                            let _ = channel.eof().await;
                            return Ok(true);
                        }
                    }
                    ChannelMsg::ExitStatus { exit_status } if exit_status != 0 => {
                        return Ok(false);
                    }
                    ChannelMsg::Eof | ChannelMsg::Close => return Ok(complete(&out)),
                    _ => {}
                }
            }
            Ok(complete(&out))
        };
        let whole = tokio::time::timeout(TIMEOUT, read)
            .await
            .map_err(|_| upstream("reading the ref advertisement timed out"))??;
        let _ = channel.close().await;
        Ok(whole.then_some(out))
    }

    /// Ends the session politely.
    pub(crate) async fn end(self) {
        let _ = self
            .handle
            .disconnect(Disconnect::ByApplication, "", "en")
            .await;
    }
}

/// A random Ed25519 private key.
///
/// # Errors
/// When the system's random source fails.
pub(crate) fn random_key() -> Result<PrivateKey, OneError> {
    use ring::rand::SecureRandom as _;
    let mut seed = [0u8; 32];
    ring::rand::SystemRandom::new()
        .fill(&mut seed)
        .map_err(|_| OneError::internal("the system's random source failed"))?;
    Ok(PrivateKey::from(Ed25519Keypair::from_seed(&seed)))
}

/// A new Ed25519 key, `comment` naming it.
///
/// # Errors
/// When the system's random source fails.
pub(crate) fn new_key(comment: &str) -> Result<Credential, OneError> {
    let mut key = random_key()?;
    key.set_comment(comment);
    let private = key
        .to_openssh(LineEnding::LF)
        .map_err(|e| OneError::internal(format!("an SSH key: {e}")))?
        .to_string();
    let public = key
        .public_key()
        .to_openssh()
        .map_err(|e| OneError::internal(format!("an SSH key: {e}")))?;
    Ok(Credential::SshKey { private, public })
}

#[cfg(test)]
mod tests {
    use ever_one_vcs_api::{Credential, RepoRef};

    use super::{Address, Expect, builtin_pins, complete, new_key, resolve};

    /// With private Git servers allowed, the
    /// SSH dial still refuses a link-local or cloud metadata address, however it is written.
    /// Controls: a private and a loopback address resolve when allowed, and are refused when not.
    #[tokio::test]
    async fn an_ssh_server_is_never_a_metadata_address() {
        let at = |host: &str| Address {
            user: "git".into(),
            host: host.into(),
            port: 22,
            prefix: String::new(),
        };
        for host in [
            "169.254.169.254",
            "fd00:ec2::254",
            "100.100.100.200",
            "::ffff:169.254.169.254",
            "fe80::1",
        ] {
            for allow_private in [true, false] {
                let refused = resolve(&at(host), allow_private)
                    .await
                    .unwrap_err()
                    .to_string();
                assert!(
                    refused.contains("network-refused"),
                    "{host}, allow_private {allow_private}: {refused}"
                );
            }
        }
        for host in ["10.0.0.5", "127.0.0.1"] {
            assert!(resolve(&at(host), true).await.is_ok(), "{host}");
            assert!(resolve(&at(host), false).await.is_err(), "{host}");
        }
    }

    #[test]
    fn ssh_addresses_parse_in_both_spellings() {
        let a = Address::parse("ssh://git@git.internal:2222/srv/git").unwrap();
        assert_eq!(
            (a.user.as_str(), a.host.as_str(), a.port, a.prefix.as_str()),
            ("git", "git.internal", 2222, "/srv/git")
        );
        let repo = RepoRef {
            host: "git".into(),
            owner: "team".into(),
            repo: "app.git".into(),
        };
        assert_eq!(a.repo_path(&repo), "/srv/git/team/app.git");
        assert_eq!(
            a.clone_url(&repo),
            "ssh://git@git.internal:2222/srv/git/team/app.git"
        );
        assert_eq!(a.known_hosts_name(), "[git.internal]:2222");
        let scp = Address::parse("git@codeberg.org").unwrap();
        assert_eq!((scp.port, scp.prefix.as_str()), (22, ""));
        assert_eq!(scp.known_hosts_name(), "codeberg.org");
        assert_eq!(Address::parse("git@host:repos").unwrap().prefix, "/repos");
        for bad in [
            "https://git.example.com",
            "ssh://git.example.com",
            "ssh://git@host:notaport",
            "ssh://git@host/../etc",
            "ssh://g it@host",
            "nobody",
        ] {
            assert!(Address::parse(bad).is_none(), "{bad}");
        }
    }

    /// A-H08-7: the four hosts' published keys are built in, whatever the connection pinned;
    /// another server's pinned key is the one it must present; a first contact takes any.
    #[test]
    fn host_keys_are_expected_as_pinned() {
        let github = Address::parse("git@github.com").unwrap();
        let e = Expect::of(&github, Some("SHA256:anything-else")).unwrap();
        assert!(e.accepts("SHA256:+DiY3wvvV6TuJJhbpZisF/zLDA0zPMSvHdkr4UvCOqU"));
        assert!(!e.accepts("SHA256:anything-else"));
        for host in ["github.com", "gitlab.com", "bitbucket.org", "codeberg.org"] {
            assert_eq!(builtin_pins(host).unwrap().len(), 3, "{host}");
        }
        let own = Address::parse("ssh://git@git.internal:2222").unwrap();
        assert_eq!(Expect::of(&own, None).unwrap(), Expect::FirstContact);
        let pinned = Expect::of(&own, Some("SHA256:abc")).unwrap();
        assert!(pinned.accepts("SHA256:abc") && !pinned.accepts("SHA256:abd"));
        assert!(Expect::of(&own, Some("not a key")).is_err());
        let Credential::SshKey { public, .. } = new_key("ever-one").unwrap() else {
            panic!("an SSH key");
        };
        let from_line = Expect::of(&own, Some(&public)).unwrap();
        assert!(matches!(from_line, Expect::Pinned(fp) if fp.starts_with("SHA256:")));
    }

    #[test]
    fn keys_are_ed25519_in_openssh_form() {
        let Credential::SshKey { private, public } = new_key("ever-one con_1").unwrap() else {
            panic!("an SSH key");
        };
        assert!(private.starts_with("-----BEGIN OPENSSH PRIVATE KEY-----"));
        assert!(public.starts_with("ssh-ed25519 AAAA") && public.ends_with("ever-one con_1"));
        let Credential::SshKey { public: other, .. } = new_key("x").unwrap() else {
            panic!("an SSH key");
        };
        assert_ne!(public.split(' ').nth(1), other.split(' ').nth(1));
    }

    #[test]
    fn an_advertisement_is_whole_at_its_flush() {
        let line = format!("{:04x}{}", 4 + 45, "a".repeat(40) + " HEAD\n");
        assert!(!complete(line.as_bytes()));
        assert!(complete(format!("{line}0000").as_bytes()));
        assert!(!complete(b"0000"), "a flush before any ref is not the end");
        assert!(!complete(&line.as_bytes()[..10]));
    }
}
