//! A stand-in Git server over SSH (tests only; feature `standin` lets the server's end-to-end
//! suite start one): `git-upload-pack '<path>'` on an SSH channel answers the ref advertisement
//! of a repository of the conformance kit's in-memory host, for the keys authorized on it. Its
//! host key can be replaced, to prove a changed key is refused.
//!
//! No object is ever served: the provider reads advertisements only.

use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use ever_one_vcs_api::conformance::model::MemoryHost;
use russh::keys::ssh_key::{HashAlg, PrivateKey};
use russh::server::{Auth, Msg, Session};
use russh::{Channel, ChannelId};

/// The user the stand-in accepts.
pub const USER: &str = "git";

/// The stand-in's state.
#[derive(Clone)]
pub struct SshStandin {
    /// Its address, as a connection names it (`ssh://git@127.0.0.1:<port>`).
    pub base: String,
    /// The repositories.
    pub host: MemoryHost,
    authorized: Arc<Mutex<Vec<String>>>,
    host_key: Arc<Mutex<PrivateKey>>,
}

fn key_data(line: &str) -> String {
    line.split_whitespace()
        .take(2)
        .collect::<Vec<_>>()
        .join(" ")
}

impl SshStandin {
    /// Lets `public` (an OpenSSH line) in.
    pub fn authorize(&self, public: &str) {
        self.authorized
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(key_data(public));
    }

    /// The host key's fingerprint now.
    #[must_use]
    pub fn fingerprint(&self) -> String {
        self.host_key
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .public_key()
            .fingerprint(HashAlg::Sha256)
            .to_string()
    }

    /// Gives the server a new host key (a reinstalled server, or someone in between).
    ///
    /// # Errors
    /// When the system's random source fails.
    pub fn replace_host_key(&self) -> std::io::Result<()> {
        let fresh = crate::ssh::random_key().map_err(std::io::Error::other)?;
        *self.host_key.lock().unwrap_or_else(PoisonError::into_inner) = fresh;
        Ok(())
    }
}

#[derive(Clone)]
struct Handler {
    host: MemoryHost,
    authorized: Arc<Mutex<Vec<String>>>,
}

impl russh::server::Handler for Handler {
    type Error = russh::Error;

    #[allow(
        clippy::unused_async_trait_impl,
        reason = "the trait's method is a future"
    )]
    async fn auth_publickey(
        &mut self,
        user: &str,
        key: russh::server::VerifiedPublicKey<'_>,
    ) -> Result<Auth, Self::Error> {
        let line = key.public_key.to_openssh().unwrap_or_default();
        let known = self
            .authorized
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains(&key_data(&line));
        Ok(if user == USER && known {
            Auth::Accept
        } else {
            Auth::reject()
        })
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

    #[allow(
        clippy::unused_async_trait_impl,
        reason = "the trait's method is a future"
    )]
    async fn exec_request(
        &mut self,
        channel: ChannelId,
        data: &[u8],
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        session.channel_success(channel)?;
        let command = String::from_utf8_lossy(data).into_owned();
        let repo = command
            .strip_prefix("git-upload-pack '")
            .and_then(|rest| rest.strip_suffix('\''))
            .map(|path| path.trim_start_matches('/').to_owned())
            .and_then(|path| {
                path.rsplit_once('/')
                    .and_then(|(owner, name)| self.host.repo(owner, name))
            });
        if let Some(repo) = repo {
            session.data(channel, crate::standin::ssh_advertisement(&repo))?;
            session.exit_status_request(channel, 0)?;
        } else {
            session.extended_data(channel, 1, b"fatal: not a git repository\n".to_vec())?;
            session.exit_status_request(channel, 128)?;
        }
        session.eof(channel)?;
        session.close(channel)?;
        Ok(())
    }
}

/// Starts a stand-in SSH server on a loopback port.
///
/// # Errors
/// When no loopback port can be bound.
///
/// # Errors
/// When no loopback port can be bound, or the system's random source fails.
pub async fn serve(host: MemoryHost) -> std::io::Result<SshStandin> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let standin = SshStandin {
        base: format!("ssh://{USER}@127.0.0.1:{}", listener.local_addr()?.port()),
        host,
        authorized: Arc::new(Mutex::new(Vec::new())),
        host_key: Arc::new(Mutex::new(
            crate::ssh::random_key().map_err(std::io::Error::other)?,
        )),
    };
    let state = standin.clone();
    tokio::spawn(async move {
        while let Ok((socket, _)) = listener.accept().await {
            // Each connection is served with the host key of the moment.
            let key = state
                .host_key
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone();
            let config = Arc::new(russh::server::Config {
                keys: vec![key],
                auth_rejection_time: Duration::from_millis(5),
                auth_rejection_time_initial: Some(Duration::ZERO),
                inactivity_timeout: Some(Duration::from_secs(30)),
                ..russh::server::Config::default()
            });
            let handler = Handler {
                host: state.host.clone(),
                authorized: state.authorized.clone(),
            };
            tokio::spawn(async move {
                if let Ok(running) = russh::server::run_stream(config, socket, handler).await {
                    let _ = running.await;
                }
            });
        }
    });
    Ok(standin)
}

#[cfg(test)]
mod host {
    use std::sync::Arc;

    use async_trait::async_trait;
    use ever_one_core::WorkspaceId;
    use ever_one_vcs_api::conformance::ScriptedHost;
    use ever_one_vcs_api::conformance::model::MemoryHost;
    use ever_one_vcs_api::{Credential, RepoRef, SourceCx, VcsProvider as _};

    use super::SshStandin;

    /// The real provider in front of a running SSH stand-in, its key authorized and the host
    /// key pinned as on a linked connection: a `vcs-conformance` host.
    pub(crate) struct SshHost {
        pub(crate) standin: SshStandin,
        pub(crate) git: crate::Git,
        pub(crate) credential: Credential,
        pub(crate) pinned: Option<String>,
        workspace: WorkspaceId,
    }

    impl SshHost {
        pub(crate) async fn start() -> Self {
            let standin = super::serve(MemoryHost::new())
                .await
                .expect("a loopback port");
            let git = crate::Git::new(true, false).expect("a client");
            let credential = git.new_ssh_key("ever-one test").await.expect("a key");
            if let Credential::SshKey { public, .. } = &credential {
                standin.authorize(public);
            }
            let mut host = Self {
                standin,
                git,
                credential,
                pinned: None,
                workspace: WorkspaceId::new(),
            };
            // Linking pins the host key on first contact.
            let proof = host
                .git
                .verify_link(ever_one_core::AccountId::new(), &host.cx())
                .await
                .expect("a first contact");
            host.pinned = proof.host_key.map(|k| k.key);
            host
        }
    }

    #[async_trait]
    impl ScriptedHost for SshHost {
        fn provider(&self) -> Arc<dyn ever_one_vcs_api::VcsProvider> {
            Arc::new(self.git.clone())
        }

        fn cx(&self) -> SourceCx {
            let mut cx = SourceCx::new(self.workspace, "con_ssh", self.credential.clone());
            cx.base_url = Some(self.standin.base.clone());
            cx.host_key.clone_from(&self.pinned);
            cx
        }

        async fn create_repo(&self, name: &str, files: &[(&str, &str)]) -> Result<RepoRef, String> {
            let repo = self
                .standin
                .host
                .create("team", &format!("{name}.git"), files);
            Ok(RepoRef {
                host: "git".into(),
                owner: repo.owner,
                repo: repo.name,
            })
        }

        async fn commit(
            &self,
            repo: &RepoRef,
            branch: &str,
            changes: &[(&str, Option<&str>)],
            message: &str,
        ) -> Result<String, String> {
            self.standin
                .host
                .commit(&repo.owner, &repo.repo, branch, changes, message)
                .ok_or_else(|| "no such repository".to_owned())
        }

        async fn tag(&self, repo: &RepoRef, name: &str, sha: &str) -> Result<(), String> {
            if self.standin.host.tag(&repo.owner, &repo.repo, name, sha) {
                Ok(())
            } else {
                Err("no such commit".to_owned())
            }
        }
    }
}

// A-H08-2 (`vcs-git` over SSH): the scenarios Git's own protocol can answer.
#[cfg(test)]
ever_one_vcs_api::vcs_conformance_refs!(async { Some(host::SshHost::start().await) });

#[cfg(test)]
mod tests {
    use ever_one_core::{AccountId, OneError};
    use ever_one_vcs_api::conformance::ScriptedHost as _;
    use ever_one_vcs_api::{CloneAuth, Credential, SourceCx, VcsProvider as _};

    use super::host::SshHost;

    /// A-H08-7: linking pins the host key on first contact; a server that later presents another
    /// key is refused (reads and the next link alike) until the new key is pinned; the new
    /// key, once accepted, works (the control).
    #[tokio::test]
    async fn a_changed_host_key_is_refused_until_accepted() {
        let host = SshHost::start().await;
        let repo = host.create_repo("app", &[("a.txt", "a")]).await.unwrap();
        let pinned = host.pinned.clone().unwrap();
        assert!(pinned.starts_with("ssh-ed25519 "));
        assert!(
            host.git
                .resolve_ref(&host.cx(), &repo, "main")
                .await
                .unwrap()
                .is_some()
        );

        host.standin.replace_host_key().unwrap();
        let refused = host
            .git
            .resolve_ref(&host.cx(), &repo, "main")
            .await
            .unwrap_err();
        assert!(
            matches!(&refused, OneError::Conflict(why) if why.starts_with("host-key-changed")
                && why.contains(&host.standin.fingerprint())),
            "{refused}"
        );
        assert!(
            host.git
                .verify_link(AccountId::new(), &host.cx())
                .await
                .is_err()
        );
        // A person checked the new fingerprint: linking with it expected hands the key back.
        let accepted = SourceCx {
            host_key: Some(host.standin.fingerprint()),
            ..host.cx()
        };
        let proof = host
            .git
            .verify_link(AccountId::new(), &accepted)
            .await
            .unwrap();
        let key = proof.host_key.unwrap();
        assert_eq!(key.fingerprint, host.standin.fingerprint());
        let repinned = SourceCx {
            host_key: Some(key.key),
            ..host.cx()
        };
        assert!(
            host.git
                .resolve_ref(&repinned, &repo, "main")
                .await
                .unwrap()
                .is_some()
        );
    }

    /// The key must be on the server; an unknown repository is none; clones carry the key and
    /// the pinned host key as `known_hosts`.
    #[tokio::test]
    async fn keys_repositories_and_clones_over_ssh() {
        let host = SshHost::start().await;
        let repo = host.create_repo("app", &[("a.txt", "a")]).await.unwrap();
        let stranger = SourceCx {
            credential: host.git.new_ssh_key("not authorized").await.unwrap(),
            ..host.cx()
        };
        let refused = host.git.repo_info(&stranger, &repo).await.unwrap_err();
        assert!(
            matches!(&refused, OneError::Forbidden(why) if why.contains("needs-credential")),
            "{refused}"
        );
        let missing = ever_one_vcs_api::RepoRef {
            repo: "nope.git".into(),
            ..repo.clone()
        };
        assert!(
            host.git
                .repo_info(&host.cx(), &missing)
                .await
                .unwrap()
                .is_none()
        );
        let info = host
            .git
            .repo_info(&host.cx(), &repo)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(info.default_branch, "main");
        let lease = host
            .git
            .clone_credential(&host.cx(), &repo, time::Duration::hours(2))
            .await
            .unwrap();
        assert_eq!(lease.url, format!("{}/team/app.git", host.standin.base));
        let CloneAuth::SshKey {
            private,
            known_hosts,
        } = &lease.auth
        else {
            panic!("an SSH key");
        };
        let Credential::SshKey { private: own, .. } = &host.credential else {
            panic!("an SSH key");
        };
        assert_eq!(private, own);
        let port = host.standin.base.rsplit(':').next().unwrap();
        assert!(
            known_hosts
                .as_deref()
                .unwrap()
                .starts_with(&format!("[127.0.0.1]:{port} ssh-ed25519 ")),
            "{known_hosts:?}"
        );
        assert!(!format!("{lease:?}").contains("PRIVATE KEY"));
        assert!(!lease.narrowed && lease.read_only);
    }

    /// A-H08-8 over SSH: a hosted installation refuses a server on a private or loopback
    /// address; the same address works where it is allowed (the control).
    #[tokio::test]
    async fn private_ssh_servers_are_refused_unless_allowed() {
        let host = SshHost::start().await;
        let hosted = crate::Git::new(false, false).unwrap();
        let refused = hosted
            .verify_link(AccountId::new(), &host.cx())
            .await
            .unwrap_err();
        assert!(
            matches!(&refused, OneError::Invalid(why) if why.starts_with("network-refused")),
            "{refused}"
        );
        let allowed = crate::Git::new(false, true).unwrap();
        assert!(
            allowed
                .verify_link(AccountId::new(), &host.cx())
                .await
                .is_ok()
        );
    }
}
