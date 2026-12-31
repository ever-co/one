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
    binary: Executable,
    dir: PathBuf,
    child: Option<Child>,
    data: Option<super::needs::Running>,
}

// The only automatic choice is the exact binary tested for this release.
// Bubblewrap cannot resolve the parent's descriptors inside its user namespace.
// Check a protected installation path and refuse replacement during a run.
pub(super) struct Executable {
    path: PathBuf,
    stamp: Option<(u64, u64, i64, i64)>,
}

fn stamp(path: &Path) -> Result<(u64, u64, i64, i64)> {
    use nix::unistd::Uid;
    use std::os::unix::fs::MetadataExt as _;
    let owned = |m: &std::fs::Metadata| {
        (m.uid() == Uid::effective().as_raw() || m.uid() == 0) && m.mode() & 0o022 == 0
    };
    for dir in path.ancestors().skip(1) {
        let info = dir.symlink_metadata()?;
        ensure!(
            info.is_dir() && owned(&info),
            "install the worker runtime in a protected directory"
        );
    }
    let meta = path.symlink_metadata()?;
    ensure!(
        meta.is_file() && meta.len() == 154_049_080 && owned(&meta) && meta.mode() & 0o111 != 0,
        "expected the pinned Linux worker runtime in a protected installation"
    );
    Ok((meta.dev(), meta.ino(), meta.ctime(), meta.ctime_nsec()))
}

impl Executable {
    fn source(&self) -> Result<&Path> {
        if let Some(expected) = self.stamp {
            ensure!(
                stamp(&self.path)? == expected,
                "worker runtime changed, restart the preview"
            );
        }
        Ok(&self.path)
    }
}

fn packaged() -> Result<Executable> {
    use nix::libc;
    use sha2::{Digest as _, Sha256};
    use std::os::unix::fs::OpenOptionsExt as _;
    let cli = std::env::current_exe()?;
    let bin = cli.parent().context("missing CLI directory")?;
    let prefix = bin.parent().context("missing CLI prefix")?;
    let path = prefix.join("libexec/ever-one/workerd");
    ensure!(
        path.try_exists()?,
        "install the One worker runtime or set ONE_APP_WORKERD to a trusted absolute executable path"
    );
    let expected = stamp(&path)?;
    let mut file = std::fs::OpenOptions::new()
        .read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&path).context("install the One worker runtime or set ONE_APP_WORKERD to a trusted absolute executable path")?;
    let mut digest = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = std::io::Read::read(&mut file, &mut buf)?;
        if n == 0 {
            break;
        }
        digest.update(&buf[..n]);
    }
    ensure!(
        hex::encode(digest.finalize()) == include_str!("workerd-linux-x64.sha256").trim(),
        "bundled worker runtime failed verification"
    );
    ensure!(
        stamp(&path)? == expected,
        "worker runtime changed during verification"
    );
    Ok(Executable {
        path,
        stamp: Some(expected),
    })
}

pub(super) fn binary() -> Result<Executable> {
    ensure!(
        Path::new("/usr/bin/bwrap").is_file(),
        "local workers require Bubblewrap"
    );
    let Some(path) = std::env::var_os("ONE_APP_WORKERD").map(PathBuf::from) else {
        return packaged();
    };
    ensure!(
        path.is_absolute() && path.is_file(),
        "ONE_APP_WORKERD must be an absolute executable path"
    );
    Ok(Executable {
        path: path.canonicalize()?,
        stamp: None,
    })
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
            data: None,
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
        if self.data.as_ref().is_some_and(|s| !s.serving()) {
            return Ok(false);
        }
        Ok(match self.child.as_mut() {
            Some(child) => child.try_wait()?.is_none(),
            None => false,
        })
    }

    pub(super) fn outbox(&self, events: bool) -> serde_json::Value {
        if events {
            return self.data.as_ref().and_then(|d| d.events.as_ref()).map_or(
                serde_json::Value::Null,
                super::events::service::Events::list,
            );
        }
        self.data
            .as_ref()
            .and_then(|d| d.outbox.as_ref())
            .map_or(serde_json::Value::Null, super::mail::Outbox::list)
    }

    pub(super) async fn start_data(
        &mut self,
        owner: Option<&crate::app_dev::owner::Owner>,
        bundle: &super::Bundle,
    ) -> Result<()> {
        self.data = Some(
            super::needs::Running::start(
                &self.dir,
                owner,
                &bundle.name,
                &bundle.needs,
                bundle.capture_mail,
                &bundle.events,
            )
            .await?,
        );
        Ok(())
    }

    pub(super) async fn load(
        &mut self,
        bundle: &super::Bundle,
        keys: &crate::app_dev::gateway::LocalKeys,
        url: &str,
        connection: &str,
    ) -> Result<()> {
        let config = bundle.config(keys, url, connection, self.data.as_ref());
        let data = self.data.as_ref().map(|s| s.path.as_path());
        let socket = self.dir.join("candidate.sock");
        let listener = UnixListener::bind(&socket)?;
        let child = tokio::time::timeout(Duration::from_secs(10), async {
            let child = spawn(self.binary.source()?, listener, &config, data).await?;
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
        // Drop the private binding listener before removing our own socket directory.
        drop(self.data.take());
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

async fn spawn(
    binary: &Path,
    listener: UnixListener,
    config: &[u8],
    data: Option<&Path>,
) -> Result<Child> {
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
    if let Some(path) = data {
        launch.arg("--ro-bind").arg(path).arg("/data.sock");
    }
    // Only the inherited listener and declared data socket reach the host. fd 0 becomes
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
