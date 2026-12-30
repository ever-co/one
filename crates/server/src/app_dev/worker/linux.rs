//! Run one local worker behind the gateway. No user-supplied runtime config,
//! working directory, network interface, host environment or package scripts.
use std::os::fd::OwnedFd;
use std::os::unix::fs::DirBuilderExt as _;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context as _, Result, ensure};
use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::process::{Child, Command};

pub(super) struct Runtime {
    binary: PathBuf,
    dir: PathBuf,
    child: Option<Child>,
}

pub(super) fn binary() -> Result<PathBuf> {
    let path = std::env::var_os("ONE_APP_WORKERD")
        .map(PathBuf::from)
        .context("set ONE_APP_WORKERD to the absolute path of a trusted workerd executable")?;
    ensure!(
        path.is_absolute() && path.is_file(),
        "ONE_APP_WORKERD must be an absolute executable path"
    );
    ensure!(
        Path::new("/usr/bin/bwrap").is_file(),
        "local workers require Bubblewrap"
    );
    Ok(path.canonicalize()?)
}

impl Runtime {
    pub(super) fn new() -> Result<Self> {
        let binary = binary()?;
        let dir = Path::new("/tmp").join(format!("one-worker-{}", ulid::Ulid::new()));
        std::fs::DirBuilder::new().mode(0o700).create(&dir)?;
        Ok(Self {
            binary,
            dir,
            child: None,
        })
    }

    pub(super) fn socket(&self) -> PathBuf {
        self.dir.join("app.sock")
    }

    pub(super) async fn stop(&mut self) {
        if let Some(mut process) = self.child.take() {
            let _ = process.kill().await;
        }
    }

    pub(super) fn serving(&mut self) -> Result<bool> {
        Ok(match self.child.as_mut() {
            Some(child) => child.try_wait()?.is_none(),
            None => false,
        })
    }

    pub(super) async fn load(&mut self, config: &[u8]) -> Result<()> {
        let socket = self.dir.join("candidate.sock");
        let listener = UnixListener::bind(&socket)?;
        let child = tokio::time::timeout(Duration::from_secs(10), async {
            let child = spawn(&self.binary, listener, config).await?;
            check_private(&socket).await?;
            Ok(child)
        })
        .await;
        let process = match child
            .context("worker startup timed out")
            .and_then(|result| result)
        {
            Ok(p) => p,
            Err(error) => {
                let _ = std::fs::remove_file(socket);
                return Err(error);
            }
        };
        std::fs::rename(socket, self.socket())?;
        self.stop().await;
        self.child = Some(process);
        Ok(())
    }
}

impl Drop for Runtime {
    fn drop(&mut self) {
        // Only the two listening sockets One created in this process's private directory.
        let _ = std::fs::remove_file(self.socket());
        let _ = std::fs::remove_file(self.dir.join("candidate.sock"));
        let _ = std::fs::remove_dir(&self.dir);
    }
}

// Test the actual socket before making it the gateway's upstream. An open
// listener or an accidental direct binding to the App must never become ready.
async fn check_private(socket: &Path) -> Result<()> {
    let mut stream = tokio::net::UnixStream::connect(socket).await?;
    stream
        .write_all(b"GET / HTTP/1.1\r\nHost: local.invalid\r\nConnection: close\r\n\r\n")
        .await?;
    let mut status = [0; 13];
    stream.read_exact(&mut status).await?;
    ensure!(
        &status == b"HTTP/1.1 403 ",
        "worker did not refuse a direct request"
    );
    Ok(())
}

async fn spawn(binary: &Path, listener: UnixListener, config: &[u8]) -> Result<Child> {
    let mut launch = Command::new("/usr/bin/bwrap");
    launch
        .env_clear()
        .current_dir("/")
        .args([
            "--die-with-parent",
            "--unshare-all",
            "--unshare-user",
            "--disable-userns",
            "--new-session",
            "--cap-drop",
            "ALL",
            "--clearenv",
            "--proc",
            "/proc",
            "--dev",
            "/dev",
            "--tmpfs",
            "/tmp",
            "--ro-bind",
        ])
        .arg(binary)
        .arg("/workerd");
    // Make only the dynamic loader and the official x86-64 build's libraries
    // visible. No home folder, checkout or host-writable directory are mounted.
    for library in [
        "/lib64/ld-linux-x86-64.so.2",
        "/lib/x86_64-linux-gnu/libm.so.6",
        "/lib/x86_64-linux-gnu/libdl.so.2",
        "/lib/x86_64-linux-gnu/librt.so.1",
        "/lib/x86_64-linux-gnu/libpthread.so.0",
        "/lib/x86_64-linux-gnu/libc.so.6",
    ] {
        launch.args(["--ro-bind", library, library]);
    }
    // The only channel to the host is the inherited listener. fd 0 becomes
    // a read-only config in the namespace. fd 2 carries the readiness event.
    let mut child = launch
        .args([
            "--ro-bind-data",
            "0",
            "/app.capnp",
            "--chdir",
            "/",
            "--",
            "/workerd",
            "serve",
            "--socket-fd",
            "http=1",
            "--control-fd",
            "2",
            "/app.capnp",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::from(OwnedFd::from(listener)))
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .context("local workers require Bubblewrap at /usr/bin/bwrap")?;
    let mut input = child.stdin.take().context("missing worker input")?;
    input.write_all(config).await?;
    drop(input);
    let errors = child.stderr.take().context("missing worker events")?;
    let mut events = BufReader::new(errors).take(4096);
    let mut line = String::new();
    events.read_line(&mut line).await?;
    let event: serde_json::Value = serde_json::from_str(&line).unwrap_or_default();
    ensure!(
        event["event"] == "listen" && event["socket"] == "http" && child.try_wait()?.is_none(),
        "worker could not start. Check the modules, compatibility date, workerd version and Bubblewrap user namespaces"
    );
    // Never mix arbitrary application log lines with machine-readable command output.
    tokio::spawn(async move {
        let _ = tokio::io::copy(&mut events.into_inner(), &mut tokio::io::sink()).await;
    });
    Ok(child)
}
