//! SSH as One uses it (spec 025 / H04 decisions 4–6): once per lifecycle step, never as the
//! steady-state control path. A provider behind a trait, so the bootstrap program is tested on a
//! fake and the real client (`russh`) passes the same scenarios against real sshd.
//!
//! **No command is built from input.** [`SshSession::exec`] takes a `&'static str`: only a
//! literal compiled into the binary can be a remote command. Values (tokens, versions, names)
//! travel on the command's standard input, never in its argument list.

pub(crate) mod russh;
pub(crate) mod scripts;
#[cfg(any(test, feature = "standin"))]
pub(crate) mod testd;
#[cfg(test)]
mod tests;
pub(crate) mod validate;

use std::time::Duration;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

/// Where to connect.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Target {
    /// An IPv4 or IPv6 address or a DNS name.
    pub(crate) host: String,
    /// The SSH port.
    pub(crate) port: u16,
    /// The login user (`root`, or a user with passwordless `sudo`).
    pub(crate) user: String,
    /// One jump host (`ProxyJump`), reached first with the same key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) jump: Option<Box<Target>>,
}

/// How to authenticate. The key never leaves One's memory; `Debug` does not print it.
#[derive(Clone)]
pub(crate) struct Key {
    /// The private key in OpenSSH format.
    pub(crate) openssh: zeroize::Zeroizing<String>,
}

impl std::fmt::Debug for Key {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Key(…)")
    }
}

/// What the client accepts as the host's key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Pin {
    /// Exactly this key (`SHA256:…`): pinned before or on the first connect.
    Expect(String),
    /// None pinned yet: accept and report what the host presented (trust on first use).
    FirstUse,
}

/// The answer of one remote command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Output {
    /// The exit status (`None` when the command was killed by a signal).
    pub(crate) status: Option<u32>,
    /// Standard output, at most 1 MiB.
    pub(crate) stdout: String,
    /// Standard error, at most 64 KiB.
    pub(crate) stderr: String,
}

impl Output {
    /// Whether the command exited 0.
    #[must_use]
    pub(crate) fn ok(&self) -> bool {
        self.status == Some(0)
    }
}

/// Why SSH failed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub(crate) enum SshError {
    /// The host presented another key than the pinned one: a changed host or a
    /// man in the middle. Nothing was sent.
    #[error("the host key changed: expected {expected}, the host presented {presented}")]
    HostKeyChanged {
        /// The pinned fingerprint.
        expected: String,
        /// What the host presented.
        presented: String,
    },
    /// The host refused the key.
    #[error("the host refused the key for {0}")]
    AuthRefused(String),
    /// No answer, or the connection broke.
    #[error("unreachable: {0}")]
    Unreachable(String),
    /// A command did not finish in time.
    #[error("timed out: {0}")]
    TimedOut(String),
    /// The key cannot be used (malformed, protected by a passphrase).
    #[error("unusable key: {0}")]
    BadKey(String),
}

impl SshError {
    /// Whether the same step may succeed if tried again.
    #[must_use]
    pub(crate) const fn transient(&self) -> bool {
        matches!(self, Self::Unreachable(_) | Self::TimedOut(_))
    }
}

/// An open SSH session.
#[async_trait]
pub(crate) trait Session: Send {
    /// The host key the session was opened with (`SHA256:…`).
    fn host_key(&self) -> &str;

    /// Runs one frozen command with `stdin` on its standard input.
    async fn exec(
        &mut self,
        command: &'static str,
        stdin: &[u8],
        timeout: Duration,
    ) -> Result<Output, SshError>;

    /// Ends the session (and the jump host's, if any).
    async fn close(self: Box<Self>);
}

/// An SSH client.
#[async_trait]
pub(crate) trait Client: Send + Sync {
    /// Opens a session, or refuses before authenticating when the host key does not match.
    async fn connect(
        &self,
        target: &Target,
        key: &Key,
        pin: &Pin,
    ) -> Result<Box<dyn Session>, SshError>;
}
