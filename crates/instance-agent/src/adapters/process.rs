//! A harness process the adapters share (Claude Code CLI, the SDK bridge, Codex): started through
//! the launcher as uid `agent`, stdin kept for later messages, stdout read line by line, a stderr
//! tail kept for failure fingerprints, the exit code watched, and the stop ladder of IA §7.3
//! (close stdin at the turn boundary → `SIGINT` after the grace → `SIGKILL` 10 s later).

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::sync::{mpsc, watch};

use crate::adapters::StopMode;
use crate::launcher::{LaunchSpec, Launcher, Sig, Signaller};

type Writer = std::pin::Pin<Box<dyn tokio::io::AsyncWrite + Send>>;

/// How long the output of an exited process is still read.
const EXIT_DRAIN: Duration = Duration::from_secs(2);

/// A running harness.
#[derive(Clone)]
#[allow(
    clippy::option_option,
    reason = "not exited / exited with an unknown code / exited with a code"
)]
pub struct Harness {
    /// Its pid (the `mcp.sock` binding).
    pub pid: Option<u32>,
    stdin: Arc<tokio::sync::Mutex<Option<Writer>>>,
    signaller: Signaller,
    exit: watch::Receiver<Option<Option<i32>>>,
    stderr: Arc<Mutex<VecDeque<String>>>,
}

impl std::fmt::Debug for Harness {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Harness")
            .field("pid", &self.pid)
            .finish_non_exhaustive()
    }
}

/// Starts `spec`; returns the harness and its stdout lines.
#[allow(
    clippy::option_option,
    reason = "the exit watch: not exited / unknown code / code"
)]
///
/// # Errors
/// The launcher could not start it.
pub async fn spawn(
    launcher: &dyn Launcher,
    spec: LaunchSpec,
) -> anyhow::Result<(Harness, mpsc::Receiver<String>)> {
    let mut process = launcher.spawn(spec).await?;
    let pid = process.pid;
    let stdin = Arc::new(tokio::sync::Mutex::new(process.stdin.take()));
    let signaller = process.signaller();
    let stderr = Arc::new(Mutex::new(VecDeque::with_capacity(20)));
    let (lines_tx, lines_rx) = mpsc::channel(1024);
    let (exit_tx, exit_rx) = watch::channel(None);
    let stdout = process.stdout.take();
    let err = process.stderr.take();
    let tail = stderr.clone();
    let mut err_task = tokio::spawn(async move {
        if let Some(err) = err {
            let mut lines = BufReader::new(err).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let mut t = tail.lock().unwrap_or_else(PoisonError::into_inner);
                if t.len() >= 20 {
                    t.pop_front();
                }
                t.push_back(crate::redact::redact(&line));
            }
        }
    });
    let mut out_task = tokio::spawn(async move {
        if let Some(out) = stdout {
            let mut lines = BufReader::with_capacity(1 << 20, out).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                if lines_tx.send(line).await.is_err() {
                    break;
                }
            }
        }
    });
    tokio::spawn(async move {
        let code = process.wait().await;
        // What the process wrote is read to the end; a child of it that keeps the pipes open is
        // not waited for (its lines are dropped after the drain).
        let drained = tokio::time::timeout(EXIT_DRAIN, async {
            let _ = (&mut out_task).await;
            let _ = (&mut err_task).await;
        })
        .await;
        if drained.is_err() {
            out_task.abort();
            err_task.abort();
        }
        let _ = exit_tx.send(Some(code));
    });
    Ok((
        Harness {
            pid,
            stdin,
            signaller,
            exit: exit_rx,
            stderr,
        },
        lines_rx,
    ))
}

impl Harness {
    /// Writes one line to stdin; `false` once stdin is closed.
    pub async fn write_line(&self, line: &str) -> bool {
        let mut guard = self.stdin.lock().await;
        let Some(w) = guard.as_mut() else {
            return false;
        };
        let ok = w.write_all(line.as_bytes()).await.is_ok()
            && w.write_all(b"\n").await.is_ok()
            && w.flush().await.is_ok();
        if !ok {
            *guard = None;
        }
        ok
    }

    /// Closes stdin (the harness finishes its turn and exits).
    pub async fn close_stdin(&self) {
        if let Some(mut w) = self.stdin.lock().await.take() {
            let _ = w.shutdown().await;
        }
    }

    /// Whether stdin is still open.
    pub async fn stdin_open(&self) -> bool {
        self.stdin.lock().await.is_some()
    }

    /// Sends a signal to the process group.
    pub fn signal(&self, sig: Sig) {
        self.signaller.send(sig);
    }

    /// The exit code once exited (`Some(None)`: exited, code unknown).
    #[must_use]
    #[allow(
        clippy::option_option,
        reason = "not exited / exited with an unknown code / exited with a code"
    )]
    pub fn exited(&self) -> Option<Option<i32>> {
        *self.exit.borrow()
    }

    /// Waits up to `within` for the exit.
    #[allow(
        clippy::option_option,
        reason = "timed out / exited with an unknown code / exited with a code"
    )]
    pub async fn wait_exit(&self, within: Duration) -> Option<Option<i32>> {
        let mut rx = self.exit.clone();
        let wait = async {
            loop {
                if let Some(code) = *rx.borrow() {
                    return code;
                }
                if rx.changed().await.is_err() {
                    return None;
                }
            }
        };
        tokio::time::timeout(within, wait).await.ok()
    }

    /// The last stderr lines (redacted).
    #[must_use]
    pub fn stderr_tail(&self) -> String {
        self.stderr
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .cloned()
            .collect::<Vec<_>>()
            .join(" | ")
    }

    /// The stop ladder: at the turn boundary close stdin and wait the grace, then `SIGINT`, then
    /// `SIGKILL` after 10 s. Returns whether it exited.
    pub async fn stop(&self, mode: StopMode) -> bool {
        if self.exited().is_some() {
            return true;
        }
        if let StopMode::AtTurnBoundary { grace } = mode {
            self.close_stdin().await;
            if self.wait_exit(grace).await.is_some() {
                return true;
            }
        }
        if !matches!(mode, StopMode::Kill) {
            self.signal(Sig::Interrupt);
            if self.wait_exit(Duration::from_secs(10)).await.is_some() {
                return true;
            }
        }
        self.signal(Sig::Kill);
        self.wait_exit(Duration::from_secs(10)).await.is_some()
    }
}

/// `major.minor.patch` → comparable triple (missing parts are 0; a suffix is ignored).
#[must_use]
pub fn semver(text: &str) -> Option<(u64, u64, u64)> {
    let token = text
        .split_whitespace()
        .find(|t| t.chars().next().is_some_and(|c| c.is_ascii_digit()))?;
    let mut parts = token
        .split(|c: char| !c.is_ascii_digit())
        .filter(|p| !p.is_empty())
        .map(|p| p.parse::<u64>().ok());
    Some((
        parts.next()??,
        parts.next().flatten().unwrap_or(0),
        parts.next().flatten().unwrap_or(0),
    ))
}

/// Runs `binary --version` (as the supervisor; the binaries are world-executable in the image).
pub async fn version_of(binary: &std::path::Path) -> Option<String> {
    let out = tokio::time::timeout(
        Duration::from_secs(20),
        tokio::process::Command::new(binary)
            .arg("--version")
            .stdin(std::process::Stdio::null())
            .output(),
    )
    .await
    .ok()?
    .ok()?;
    let text = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    (!text.is_empty()).then_some(text)
}

#[cfg(test)]
mod tests {
    use super::semver;

    /// A child that keeps stdout open does not hold the exit back (IA §7.3: the exit drives the
    /// task's next state).
    #[cfg(unix)]
    #[tokio::test]
    async fn the_exit_is_not_held_by_a_child_keeping_the_pipes() {
        let spec = crate::launcher::LaunchSpec {
            name: "t".into(),
            argv: vec![
                "/bin/sh".into(),
                "-c".into(),
                "echo hello; (sleep 30 &) ; exit 3".into(),
            ],
            cwd: std::env::temp_dir(),
            env: vec![("PATH".into(), "/usr/bin:/bin".into())],
        };
        let (harness, mut lines) = super::spawn(&crate::launcher::DirectLauncher, spec)
            .await
            .unwrap();
        assert_eq!(lines.recv().await.as_deref(), Some("hello"));
        let code = harness
            .wait_exit(std::time::Duration::from_secs(10))
            .await
            .expect("the exit within the drain, not after the child");
        assert_eq!(code, Some(3));
        assert!(lines.recv().await.is_none(), "the lines end with the drain");
    }

    #[test]
    fn versions_parse() {
        assert_eq!(semver("2.1.302 (Claude Code)"), Some((2, 1, 302)));
        assert_eq!(semver("codex-cli 0.163.0"), Some((0, 163, 0)));
        assert_eq!(semver("OpenClaw 2026.10.6"), Some((2026, 10, 6)));
        assert_eq!(
            semver("v1.55.1-python"),
            None,
            "a v prefix is not a number token"
        );
        assert_eq!(semver("no version"), None);
    }
}
