//! Launchers (spec 016 decision 20): how a harness (or briefing's `git`) starts as uid `agent`.
//!
//! - **`direct`**: a child process of the supervisor (pods under `run --init`, containers, tests).
//! - **`systemd`** (VM guests): the supervisor writes `/run/ever-instance-agent/runs/<name>.json`,
//!   starts `ever-harness@<name>.service` (allowed by the image's polkit rule); the unit runs
//!   `ever-instance-agent harness-shim --run <name>` as `agent`, which binds `runs/<name>.sock`,
//!   waits for the supervisor, spawns the command in its own process group and relays stdin,
//!   stdout, stderr, signals and the exit status over that socket. (The shim's 8 MiB buffer and
//!   reconnect across a supervisor restart are the agent runtime v1's: spec 016 decision 30.)
//!
//! The socket protocol: frames of `[kind: u8][len: u32 BE][payload]`; kinds `0` stdin (empty = EOF),
//! `1` stdout, `2` stderr, `3` exit (`i32` BE: the code, or −signal), `4` signal request (`i32`), `5`
//! pid (`u32`).

use std::path::PathBuf;
use std::pin::Pin;
use std::time::Duration;

use anyhow::Context as _;
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite};
use tokio::sync::{mpsc, oneshot};

/// What to start.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LaunchSpec {
    /// A run id, or `<task>-brief`.
    pub name: String,
    /// The command line.
    pub argv: Vec<String>,
    /// Working directory.
    pub cwd: PathBuf,
    /// The whole environment (built from scratch, IA §11.5; never a secret).
    pub env: Vec<(String, String)>,
}

/// Signals a launcher can deliver to the process group.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sig {
    /// `SIGINT`.
    Interrupt,
    /// `SIGTERM`.
    Terminate,
    /// `SIGKILL`.
    Kill,
}

#[cfg_attr(
    not(unix),
    allow(dead_code, reason = "signals are numbered on unix only")
)]
impl Sig {
    const fn number(self) -> i32 {
        match self {
            Self::Interrupt => 2,
            Self::Terminate => 15,
            Self::Kill => 9,
        }
    }
}

type Reader = Pin<Box<dyn AsyncRead + Send>>;
type Writer = Pin<Box<dyn AsyncWrite + Send>>;

/// A started process.
pub struct Process {
    /// Its pid, when known (the `mcp.sock` run binding).
    pub pid: Option<u32>,
    /// Its stdin.
    pub stdin: Option<Writer>,
    /// Its stdout.
    pub stdout: Option<Reader>,
    /// Its stderr.
    pub stderr: Option<Reader>,
    exit: oneshot::Receiver<Option<i32>>,
    signal: mpsc::Sender<Sig>,
}

impl std::fmt::Debug for Process {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Process")
            .field("pid", &self.pid)
            .finish_non_exhaustive()
    }
}

/// A handle that can signal a process after its pipes were taken.
#[derive(Debug, Clone)]
pub struct Signaller(mpsc::Sender<Sig>);

impl Signaller {
    /// Sends `sig` to the process group.
    pub fn send(&self, sig: Sig) {
        let _ = self.0.try_send(sig);
    }
}

impl Process {
    /// A signal handle.
    #[must_use]
    pub fn signaller(&self) -> Signaller {
        Signaller(self.signal.clone())
    }

    /// A process that wrote `stdout` and `stderr` and exited with `code` (a test's worker).
    #[cfg(test)]
    pub(crate) fn ended(stdout: &[u8], stderr: &str, code: i32) -> Self {
        let (exit, exit_rx) = oneshot::channel();
        let _ = exit.send(Some(code));
        let reader = |bytes: &[u8]| -> Option<Reader> {
            Some(Box::pin(std::io::Cursor::new(bytes.to_vec())))
        };
        Self {
            pid: None,
            stdin: None,
            stdout: reader(stdout),
            stderr: reader(stderr.as_bytes()),
            exit: exit_rx,
            signal: mpsc::channel(8).0,
        }
    }

    /// Waits for the exit status (`None` when it is unknown).
    pub async fn wait(self) -> Option<i32> {
        self.exit.await.ok().flatten()
    }
}

/// Starts processes as the harness user.
#[async_trait]
pub trait Launcher: Send + Sync + 'static {
    /// Starts `spec`.
    async fn spawn(&self, spec: LaunchSpec) -> anyhow::Result<Process>;

    /// Stops the process started as `name` by an earlier supervisor, if any (a unit that outlived
    /// a restart). The direct launcher's children die with it: nothing to do.
    async fn stop(&self, name: &str) {
        let _ = name;
    }

    /// Runs `spec` to completion: `(exit code, stdout)` (bounded by `within`).
    async fn capture(&self, spec: LaunchSpec, within: Duration) -> anyhow::Result<(i32, String)> {
        let mut p = self.spawn(spec).await?;
        drop(p.stdin.take());
        let mut out = p.stdout.take();
        let mut err = p.stderr.take();
        let run = async {
            let mut text = String::new();
            let drain_err = async {
                if let Some(e) = err.as_mut() {
                    let mut sink = Vec::new();
                    let _ = e.read_to_end(&mut sink).await;
                }
            };
            let read_out = async {
                if let Some(o) = out.as_mut() {
                    let _ = o.read_to_string(&mut text).await;
                }
            };
            tokio::join!(drain_err, read_out);
            text
        };
        let text = tokio::time::timeout(within, run)
            .await
            .map_err(|_| anyhow::anyhow!("no answer in {within:?}"))?;
        let signaller = p.signaller();
        let Ok(code) = tokio::time::timeout(within, p.wait()).await else {
            signaller.send(Sig::Kill);
            anyhow::bail!("did not exit in {within:?}");
        };
        Ok((code.unwrap_or(-1), text))
    }

    /// Runs `spec` to completion: `(exit code, stderr tail)`.
    async fn oneshot(&self, spec: LaunchSpec) -> anyhow::Result<(i32, String)> {
        let mut p = self.spawn(spec).await?;
        drop(p.stdin.take());
        let mut out = p.stdout.take();
        let mut err = p.stderr.take();
        let drain_out = async {
            if let Some(o) = out.as_mut() {
                let mut sink = Vec::new();
                let _ = o.read_to_end(&mut sink).await;
            }
        };
        let read_err = async {
            let mut buf = Vec::new();
            if let Some(e) = err.as_mut() {
                let _ = e.read_to_end(&mut buf).await;
            }
            buf
        };
        let ((), errbuf) = tokio::join!(drain_out, read_err);
        let code = p.wait().await.unwrap_or(-1);
        let text = String::from_utf8_lossy(&errbuf);
        let tail: String = text.lines().rev().take(5).collect::<Vec<_>>().join(" | ");
        Ok((code, crate::redact::redact(&tail)))
    }
}

/// A child process of the supervisor.
#[derive(Debug, Default, Clone, Copy)]
pub struct DirectLauncher;

#[async_trait]
impl Launcher for DirectLauncher {
    async fn spawn(&self, spec: LaunchSpec) -> anyhow::Result<Process> {
        let (program, args) = spec.argv.split_first().context("an empty command line")?;
        let mut command = tokio::process::Command::new(program);
        command
            .args(args)
            .current_dir(&spec.cwd)
            .env_clear()
            .envs(spec.env.iter().cloned())
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        #[cfg(unix)]
        command.process_group(0);
        let mut child = command
            .spawn()
            .with_context(|| format!("start {program}"))?;
        let pid = child.id();
        let stdin = child.stdin.take().map(|s| Box::pin(s) as Writer);
        let stdout = child.stdout.take().map(|s| Box::pin(s) as Reader);
        let stderr = child.stderr.take().map(|s| Box::pin(s) as Reader);
        let (exit_tx, exit_rx) = oneshot::channel();
        let (sig_tx, mut sig_rx) = mpsc::channel::<Sig>(8);
        tokio::spawn(async move {
            let status = loop {
                tokio::select! {
                    status = child.wait() => break status.ok(),
                    sig = sig_rx.recv() => match sig {
                        Some(sig) => {
                            #[cfg(unix)]
                            if let Some(pid) = pid.and_then(|p| i32::try_from(p).ok()) {
                                let _ = nix::sys::signal::killpg(
                                    nix::unistd::Pid::from_raw(pid),
                                    nix::sys::signal::Signal::try_from(sig.number()).ok(),
                                );
                                continue;
                            }
                            let _ = sig;
                            let _ = child.start_kill();
                        }
                        None => break child.wait().await.ok(),
                    },
                }
            };
            let _ = exit_tx.send(status.and_then(exit_code));
        });
        Ok(Process {
            pid,
            stdin,
            stdout,
            stderr,
            exit: exit_rx,
            signal: sig_tx,
        })
    }
}

#[allow(
    clippy::needless_pass_by_value,
    reason = "an ExitStatus is a copyable integer"
)]
fn exit_code(status: std::process::ExitStatus) -> Option<i32> {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt as _;
        status.code().or_else(|| status.signal().map(|s| -s))
    }
    #[cfg(not(unix))]
    {
        status.code()
    }
}

#[cfg(unix)]
pub use unix::{SystemdLauncher, harness_shim, shared_with_harness, unit_name};

#[cfg(unix)]
mod unix {
    use std::path::{Path, PathBuf};
    use std::time::Duration;

    use anyhow::Context as _;
    use async_trait::async_trait;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use tokio::net::{UnixListener, UnixStream};
    use tokio::sync::{mpsc, oneshot};

    use super::{LaunchSpec, Launcher, Process, Reader, Sig, Writer};

    async fn write_frame<W: tokio::io::AsyncWrite + Unpin>(
        w: &mut W,
        kind: u8,
        payload: &[u8],
    ) -> std::io::Result<()> {
        let len = u32::try_from(payload.len()).unwrap_or(u32::MAX);
        let mut head = [0u8; 5];
        head[0] = kind;
        head[1..].copy_from_slice(&len.to_be_bytes());
        w.write_all(&head).await?;
        w.write_all(payload).await?;
        w.flush().await
    }

    async fn read_frame<R: tokio::io::AsyncRead + Unpin>(
        r: &mut R,
    ) -> std::io::Result<(u8, Vec<u8>)> {
        let mut head = [0u8; 5];
        r.read_exact(&mut head).await?;
        let len = u32::from_be_bytes([head[1], head[2], head[3], head[4]]) as usize;
        if len > 8 * 1024 * 1024 {
            return Err(std::io::Error::other("frame too large"));
        }
        let mut payload = vec![0u8; len];
        r.read_exact(&mut payload).await?;
        Ok((head[0], payload))
    }

    /// The unit instance name for a run: `[a-z0-9_]` (the image's polkit rule).
    #[must_use]
    pub fn unit_name(name: &str) -> String {
        name.chars()
            .filter_map(|c| match c {
                'A'..='Z' => Some(c.to_ascii_lowercase()),
                'a'..='z' | '0'..='9' | '_' => Some(c),
                '-' => Some('_'),
                _ => None,
            })
            .collect()
    }

    /// Group `agentsock` (the supervisor and the harness share it) and `mode`, when the group
    /// exists (the image); elsewhere nothing changes. No setgid bit: the supervisor's unit refuses
    /// one (`RestrictSUIDSGID=yes`), so a mode carrying it would fail as a whole.
    pub fn shared_with_harness(path: &Path, mode: u32) {
        use std::os::unix::fs::PermissionsExt as _;
        if let Ok(Some(group)) = nix::unistd::Group::from_name("agentsock") {
            if let Err(error) = nix::unistd::chown(path, None, Some(group.gid)) {
                tracing::warn!(path = %path.display(), %error, "chgrp agentsock");
            }
            if let Err(error) =
                std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode & !0o6000))
            {
                tracing::warn!(path = %path.display(), %error, "chmod");
            }
        }
    }

    /// The systemd launcher (VM guests).
    #[derive(Debug, Clone)]
    pub struct SystemdLauncher {
        /// `/run/ever-instance-agent`.
        pub run_dir: PathBuf,
        /// `systemctl` (tests substitute a script).
        pub systemctl: PathBuf,
    }

    impl SystemdLauncher {
        /// The image's layout.
        #[must_use]
        pub fn new(run_dir: &Path) -> Self {
            Self {
                run_dir: run_dir.to_path_buf(),
                systemctl: PathBuf::from("systemctl"),
            }
        }
    }

    #[async_trait]
    impl Launcher for SystemdLauncher {
        async fn spawn(&self, spec: LaunchSpec) -> anyhow::Result<Process> {
            // The image's polkit rule admits `ever-harness@[a-z0-9_]+.service` only.
            let name = unit_name(&spec.name);
            anyhow::ensure!(!name.is_empty(), "an empty run name");
            let runs = self.run_dir.join("runs");
            tokio::fs::create_dir_all(&runs).await.ok();
            shared_with_harness(&runs, 0o1770);
            let json = runs.join(format!("{name}.json"));
            let sock = runs.join(format!("{name}.sock"));
            let _ = tokio::fs::remove_file(&sock).await;
            let _ = tokio::fs::remove_file(&json).await;
            {
                use tokio::io::AsyncWriteExt as _;
                // `create_new` never follows a link someone left at this path.
                let mut file = tokio::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&json)
                    .await
                    .with_context(|| format!("write {}", json.display()))?;
                file.write_all(&serde_json::to_vec(&spec)?).await?;
            }
            shared_with_harness(&json, 0o640);
            let status = tokio::process::Command::new(&self.systemctl)
                .arg("start")
                .arg("--no-block")
                .arg(format!("ever-harness@{name}.service"))
                .status()
                .await
                .context("systemctl")?;
            anyhow::ensure!(
                status.success(),
                "systemctl start ever-harness@{name} failed"
            );
            let mut stream = None;
            for _ in 0..100 {
                if let Ok(s) = UnixStream::connect(&sock).await {
                    stream = Some(s);
                    break;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            let stream = stream.context("the harness shim did not open its socket in 10 s")?;
            Ok(attach(stream).await)
        }

        async fn stop(&self, name: &str) {
            let name = unit_name(name);
            if name.is_empty() {
                return;
            }
            let stop = tokio::process::Command::new(&self.systemctl)
                .arg("stop")
                .arg(format!("ever-harness@{name}.service"))
                .status();
            if let Ok(Ok(status)) = tokio::time::timeout(Duration::from_secs(30), stop).await
                && !status.success()
            {
                tracing::debug!(unit = %name, "systemctl stop failed");
            }
        }
    }

    /// Wraps a shim connection as a [`Process`].
    pub(super) async fn attach(stream: UnixStream) -> Process {
        let (mut rd, mut wr) = stream.into_split();
        let (stdout_w, stdout_r) = tokio::io::duplex(64 * 1024);
        let (stderr_w, stderr_r) = tokio::io::duplex(64 * 1024);
        let (stdin_w, mut stdin_r) = tokio::io::duplex(64 * 1024);
        let (exit_tx, exit_rx) = oneshot::channel();
        let (sig_tx, mut sig_rx) = mpsc::channel::<Sig>(8);
        let (pid_tx, pid_rx) = oneshot::channel::<u32>();
        // Socket → pipes.
        tokio::spawn(async move {
            let (mut out, mut err) = (stdout_w, stderr_w);
            let mut pid_tx = Some(pid_tx);
            let mut code = None;
            while let Ok((kind, payload)) = read_frame(&mut rd).await {
                match kind {
                    1 => {
                        let _ = out.write_all(&payload).await;
                    }
                    2 => {
                        let _ = err.write_all(&payload).await;
                    }
                    3 if payload.len() == 4 => {
                        code = Some(i32::from_be_bytes([
                            payload[0], payload[1], payload[2], payload[3],
                        ]));
                        break;
                    }
                    5 if payload.len() == 4 => {
                        if let Some(tx) = pid_tx.take() {
                            let _ = tx.send(u32::from_be_bytes([
                                payload[0], payload[1], payload[2], payload[3],
                            ]));
                        }
                    }
                    _ => {}
                }
            }
            drop(out);
            drop(err);
            let _ = exit_tx.send(code);
        });
        // Pipes and signals → socket.
        tokio::spawn(async move {
            let mut buf = vec![0u8; 16 * 1024];
            let mut stdin_open = true;
            loop {
                tokio::select! {
                    n = stdin_r.read(&mut buf), if stdin_open => {
                        let n = n.unwrap_or(0);
                        if write_frame(&mut wr, 0, &buf[..n]).await.is_err() {
                            break;
                        }
                        stdin_open = n > 0;
                    }
                    sig = sig_rx.recv() => {
                        let Some(sig) = sig else { break };
                        if write_frame(&mut wr, 4, &sig.number().to_be_bytes()).await.is_err() {
                            break;
                        }
                    }
                }
            }
        });
        let pid = tokio::time::timeout(Duration::from_secs(10), pid_rx)
            .await
            .ok()
            .and_then(Result::ok);
        Process {
            pid,
            stdin: Some(Box::pin(stdin_w) as Writer),
            stdout: Some(Box::pin(stdout_r) as Reader),
            stderr: Some(Box::pin(stderr_r) as Reader),
            exit: exit_rx,
            signal: sig_tx,
        }
    }

    /// `harness-shim --run <name>`: binds `runs/<name>.sock`, accepts the supervisor (`peer_uid`, when
    /// given), spawns the command of `runs/<name>.json` in its own process group and relays.
    ///
    /// # Errors
    /// The spec cannot be read, the socket bound or the command started.
    pub async fn harness_shim(
        run_dir: &Path,
        name: &str,
        peer_uid: Option<u32>,
    ) -> anyhow::Result<i32> {
        let runs = run_dir.join("runs");
        let spec: LaunchSpec = serde_json::from_slice(
            &tokio::fs::read(runs.join(format!("{name}.json")))
                .await
                .context("the run spec")?,
        )
        .context("the run spec")?;
        let sock = runs.join(format!("{name}.sock"));
        let _ = tokio::fs::remove_file(&sock).await;
        let listener =
            UnixListener::bind(&sock).with_context(|| format!("bind {}", sock.display()))?;
        {
            use std::os::unix::fs::PermissionsExt as _;
            let _ = std::fs::set_permissions(&sock, std::fs::Permissions::from_mode(0o666));
        }
        let stream = loop {
            let (stream, _) = tokio::time::timeout(Duration::from_secs(60), listener.accept())
                .await
                .context("the supervisor did not connect in 60 s")??;
            let uid = stream.peer_cred().map(|c| c.uid()).ok();
            if peer_uid.is_none() || uid == peer_uid {
                break stream;
            }
            tracing::warn!(?uid, "harness-shim: refused a peer");
        };
        let _ = tokio::fs::remove_file(&sock).await;
        let process = super::DirectLauncher.spawn(spec).await?;
        relay_process(stream, process).await
    }

    async fn relay_process(stream: UnixStream, mut process: Process) -> anyhow::Result<i32> {
        let (mut rd, wr) = stream.into_split();
        let wr = std::sync::Arc::new(tokio::sync::Mutex::new(wr));
        if let Some(pid) = process.pid {
            write_frame(&mut *wr.lock().await, 5, &pid.to_be_bytes()).await?;
        }
        let mut stdin = process.stdin.take();
        let signaller = process.signaller();
        let pump =
            |mut r: Reader,
             kind: u8,
             wr: std::sync::Arc<tokio::sync::Mutex<tokio::net::unix::OwnedWriteHalf>>| async move {
                let mut buf = vec![0u8; 16 * 1024];
                loop {
                    let n = r.read(&mut buf).await.unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    if write_frame(&mut *wr.lock().await, kind, &buf[..n])
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
            };
        let out = process
            .stdout
            .take()
            .map(|r| tokio::spawn(pump(r, 1, wr.clone())));
        let err = process
            .stderr
            .take()
            .map(|r| tokio::spawn(pump(r, 2, wr.clone())));
        let control = tokio::spawn(async move {
            while let Ok((kind, payload)) = read_frame(&mut rd).await {
                match kind {
                    0 => {
                        if payload.is_empty() {
                            stdin = None;
                        } else if let Some(s) = stdin.as_mut() {
                            let _ = s.write_all(&payload).await;
                            let _ = s.flush().await;
                        }
                    }
                    4 if payload.len() == 4 => {
                        let n =
                            i32::from_be_bytes([payload[0], payload[1], payload[2], payload[3]]);
                        let sig = match n {
                            2 => Sig::Interrupt,
                            9 => Sig::Kill,
                            _ => Sig::Terminate,
                        };
                        signaller.send(sig);
                    }
                    _ => {}
                }
            }
            // The supervisor went away: v0 stops the run (decision 20).
            signaller.send(Sig::Terminate);
        });
        let code = process.wait().await.unwrap_or(-1);
        // What the process wrote is relayed to the end; a child of it that keeps the pipes open
        // does not hold the exit back.
        for mut task in [out, err].into_iter().flatten() {
            if tokio::time::timeout(Duration::from_secs(2), &mut task)
                .await
                .is_err()
            {
                task.abort();
            }
        }
        let _ = write_frame(&mut *wr.lock().await, 3, &code.to_be_bytes()).await;
        control.abort();
        Ok(code)
    }

    #[cfg(test)]
    mod tests {
        use super::{attach, relay_process};
        use crate::launcher::{DirectLauncher, LaunchSpec, Launcher as _};
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        #[tokio::test]
        async fn the_shim_protocol_relays_stdio_and_the_exit_code() {
            let (a, b) = tokio::net::UnixStream::pair().unwrap();
            let process = DirectLauncher
                .spawn(LaunchSpec {
                    name: "t".into(),
                    argv: vec![
                        "sh".into(),
                        "-c".into(),
                        "read x; echo got:$x; echo oops >&2; exit 3".into(),
                    ],
                    cwd: std::env::temp_dir(),
                    env: vec![("PATH".into(), "/usr/bin:/bin".into())],
                })
                .await
                .unwrap();
            let shim = tokio::spawn(relay_process(b, process));
            let mut p = attach(a).await;
            assert!(p.pid.is_some());
            let mut stdin = p.stdin.take().unwrap();
            stdin.write_all(b"hello\n").await.unwrap();
            drop(stdin);
            let mut out = String::new();
            p.stdout
                .take()
                .unwrap()
                .read_to_string(&mut out)
                .await
                .unwrap();
            let mut err = String::new();
            p.stderr
                .take()
                .unwrap()
                .read_to_string(&mut err)
                .await
                .unwrap();
            assert_eq!(out.trim(), "got:hello");
            assert_eq!(err.trim(), "oops");
            assert_eq!(p.wait().await, Some(3));
            assert_eq!(shim.await.unwrap().unwrap(), 3);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{DirectLauncher, LaunchSpec, Launcher as _};

    #[tokio::test]
    async fn oneshot_reports_the_code_and_a_redacted_stderr_tail() {
        let (argv, path) = if cfg!(windows) {
            (
                vec![
                    "cmd".to_owned(),
                    "/C".to_owned(),
                    "echo token ghp_abcdefghijklmnopqrstuvwxyz0123456789 1>&2 & exit 4".to_owned(),
                ],
                std::env::var("PATH").unwrap_or_default(),
            )
        } else {
            (
                vec![
                    "sh".to_owned(),
                    "-c".to_owned(),
                    "echo token ghp_abcdefghijklmnopqrstuvwxyz0123456789 >&2; exit 4".to_owned(),
                ],
                "/usr/bin:/bin".to_owned(),
            )
        };
        let mut env = vec![("PATH".to_owned(), path)];
        if cfg!(windows) {
            env.push((
                "SystemRoot".to_owned(),
                std::env::var("SystemRoot").unwrap_or_default(),
            ));
        }
        let (code, tail) = DirectLauncher
            .oneshot(LaunchSpec {
                name: "t".into(),
                argv,
                cwd: std::env::temp_dir(),
                env,
            })
            .await
            .unwrap();
        assert_eq!(code, 4);
        assert!(
            tail.contains("[REDACTED]") && !tail.contains("ghp_"),
            "{tail}"
        );
    }
}
