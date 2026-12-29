//! Only the supervisor can send enrollment requests. The child's own ready
//! line pins its control key. Every proof echoes the effective public binding.
use super::{
    ClaimState, Config, Es256PublicKey, GatewayWish, NodeReceipt, Result,
    disk::{self, Prepared},
    io, refused, unavailable,
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    fs::File,
    os::fd::AsRawFd as _,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader},
    net::UnixStream,
    process::{Child, ChildStdin, ChildStdout, Command},
    time::{sleep, timeout},
};

const WAIT: Duration = Duration::from_secs(8);

pub(super) struct Running {
    _lock: File,
    gateway: Child,
    edge: Child,
    control: Value,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    generation: u64,
    pub entry: PathBuf,
    pub wish: GatewayWish,
    front: PathBuf,
    inner: PathBuf,
}

fn unix(path: &Path) -> String {
    format!("unix/{}", path.display())
}

fn config(c: &Config, entry: &Path, inner: &Path, front: &Path) -> Value {
    let proxy = |upstream: &Path| {
        json!({
            "handler":"reverse_proxy","upstreams":[{"dial":unix(upstream)}],
            "headers":{"request":{"delete":["X-Ever-Route"]}},
            "transport":{"protocol":"http","versions":["1.1"]}
        })
    };
    let server = |path: &Path, routes: Vec<Value>| {
        json!({
            "listen":[format!("{}|0600",unix(path))],"automatic_https":{"disable":true},
            "protocols":["h1"],"routes":routes
        })
    };
    let deny = json!({"handle":[{"handler":"static_response","status_code":421}]});
    let mut hosts = vec![&c.home_host];
    let mut upstreams = vec![];
    if let Some(app) = &c.app {
        hosts.push(&app.host);
        upstreams.push(
            json!({"match":[{"host":[app.host],"header":{"X-Ever-Route":[app.route]}}],
            "handle":[proxy(&app.path)],"terminal":true}),
        );
    }
    upstreams.push(deny.clone());
    let outer = json!({"match":[{"host":hosts}],"handle":[proxy(front)],"terminal":true});
    json!({
        "admin":{"disabled":true,"config":{"persist":false}},
        "apps":{"http":{"servers":{
            "outer":server(entry,vec![outer,deny]),
            "inner":server(inner,upstreams)
        }}}
    })
}

fn command(file: &File, dir: &Path) -> Command {
    let mut command = Command::new(format!("/proc/self/fd/{}", file.as_raw_fd()));
    command
        .kill_on_drop(true)
        .env_clear()
        .env("HOME", dir)
        .env("XDG_DATA_HOME", dir)
        .env("XDG_CONFIG_HOME", dir)
        .env("GOMAXPROCS", "2")
        .env("TOKIO_WORKER_THREADS", "2")
        .current_dir(dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    command
}

async fn read(stdout: &mut BufReader<ChildStdout>) -> Result<Value> {
    let mut line = Vec::new();
    stdout
        .take(8193)
        .read_until(b'\n', &mut line)
        .await
        .map_err(io)?;
    if line.len() > 8192 || line.last() != Some(&b'\n') {
        return Err(unavailable());
    }
    serde_json::from_slice(&line).map_err(|_| refused())
}

async fn connect(child: &Child, path: &Path) -> Result<UnixStream> {
    disk::socket(path)?;
    let socket = UnixStream::connect(path).await.map_err(io)?;
    let peer = socket.peer_cred().map_err(io)?;
    let pid = peer
        .pid()
        .and_then(|id| u32::try_from(id).ok())
        .ok_or_else(refused)?;
    if peer.uid() != nix::unistd::geteuid().as_raw() || child.id() != Some(pid) {
        return Err(refused());
    }
    Ok(socket)
}

#[derive(Deserialize)]
#[serde(tag = "state", rename_all = "snake_case", deny_unknown_fields)]
enum Status {
    Unclaimed,
    Offered { hash: [u8; 32], expires_at: i64 },
    Claimed,
}

impl Running {
    pub(super) async fn start(c: &Config, wish: &GatewayWish, p: Prepared) -> Result<Self> {
        let front = p.folder.join("gateway.sock");
        let inner = p.folder.join("inner.sock");
        let entry = p.folder.join("entry.sock");
        let file = p.folder.join("caddy.json");
        disk::persist(
            &file,
            config(c, &entry, &inner, &front).to_string().as_bytes(),
            0o600,
        )?;
        let mut gateway = command(&p.gateway, &p.folder)
            .arg("serve")
            .arg("--gateway")
            .arg(&c.gateway)
            .arg("--workspace")
            .arg(format!("wks_{}", c.workspace))
            .arg("--home")
            .arg(&c.home_host)
            .arg("--pin")
            .arg(p.folder.join("pin.json"))
            .args(["--keys", "-", "--admin-pipe", "--reach", "node", "--inner"])
            .arg(&inner)
            .arg("--front")
            .arg(format!("socket:{}", front.display()))
            .arg("--link")
            .arg(format!("socket:{}", c.link.display()))
            .arg("--link-audience")
            .arg(&c.audience)
            .arg("--digest")
            .arg(&c.digest)
            .env(
                "EVER_APP_GATEWAY_STORE",
                format!("file:{}", c.state.join(disk::STORE).display()),
            )
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .map_err(io)?;
        let mut stdin = gateway.stdin.take().ok_or_else(unavailable)?;
        let mut stdout = BufReader::new(gateway.stdout.take().ok_or_else(unavailable)?);
        stdin.write_all(&p.key).await.map_err(io)?;
        drop(p.key);
        let ready = timeout(Duration::from_secs(30), read(&mut stdout))
            .await
            .map_err(|_| unavailable())??;
        if ready["ready"] != true
            || ready["front"] != format!("socket:{}", front.display())
            || ready.get("services").is_some()
        {
            return Err(refused());
        }
        let edge = command(&p.caddy, &p.folder)
            .args(["run", "--config"])
            .arg(file)
            .spawn()
            .map_err(io)?;
        let mut result = Self {
            _lock: p.lock,
            gateway,
            edge,
            control: ready["control"].clone(),
            stdin,
            stdout,
            generation: p.generation,
            entry,
            wish: wish.clone(),
            front,
            inner,
        };
        result.exchange(c, &json!({"op":"observe"})).await?;
        timeout(WAIT, async {
            while !result.exited() {
                if result.health(c).await.is_ok() {
                    return Ok(());
                }
                sleep(Duration::from_millis(40)).await;
            }
            Err(unavailable())
        })
        .await
        .map_err(|_| unavailable())??;
        Ok(result)
    }

    pub(super) fn exited(&mut self) -> bool {
        !matches!(self.edge.try_wait(), Ok(None)) || !matches!(self.gateway.try_wait(), Ok(None))
    }

    pub(super) async fn health(&self, c: &Config) -> Result<()> {
        timeout(WAIT, async {
            disk::dependencies(c)?;
            connect(&self.gateway, &self.front).await?;
            connect(&self.gateway, &self.front.with_file_name("admin.sock")).await?;
            connect(&self.edge, &self.inner).await?;
            let mut socket = connect(&self.edge, &self.entry).await?;
            let request = format!(
                "GET /.ever/claim HTTP/1.1\r\nHost: {}\r\nConnection: close\r\n\r\n",
                c.home_host
            );
            socket.write_all(request.as_bytes()).await.map_err(io)?;
            let mut answer = Vec::new();
            socket
                .take(16384)
                .read_to_end(&mut answer)
                .await
                .map_err(io)?;
            let text = std::str::from_utf8(&answer).map_err(|_| refused())?;
            if !matches!(text.split_whitespace().nth(1), Some("200" | "404" | "503"))
                || !text
                    .to_ascii_lowercase()
                    .contains("\r\nx-ever-request-id: req_")
            {
                return Err(unavailable());
            }
            Ok(())
        })
        .await
        .map_err(|_| unavailable())?
    }

    pub(super) async fn exchange(&mut self, c: &Config, command: &Value) -> Result<NodeReceipt> {
        let id = ulid::Ulid::new().to_string();
        let command = json!({"id":id,"command":command});
        let answer = timeout(WAIT, async {
            self.stdin
                .write_all(format!("{command}\n").as_bytes())
                .await
                .map_err(io)?;
            read(&mut self.stdout).await
        })
        .await;
        let Ok(Ok(response)) = answer else {
            // A late response cannot become evidence for the next command.
            let _ = self.gateway.start_kill();
            return Err(unavailable());
        };
        let expected = json!({"workspace":format!("wks_{}",self.wish.workspace),"gateway":self.wish.gateway,
            "home":self.wish.home_host,"pin":{"key":self.wish.policy_key,"owner":c.owner},"control":self.control});
        if response["id"] != id || response["binding"] != expected {
            let _ = self.gateway.start_kill();
            return Err(refused());
        }
        if response["ok"] != true {
            return Err(refused());
        }
        let control = Es256PublicKey::from_jwk(&self.control).ok_or_else(refused)?;
        if control.jwk(&control.thumbprint()) != self.control
            || self.control == self.wish.policy_key
        {
            return Err(refused());
        }
        let claim =
            match serde_json::from_value(response["claim"].clone()).map_err(|_| refused())? {
                Status::Unclaimed => ClaimState::Unclaimed,
                Status::Offered { hash, expires_at } => ClaimState::Offered { hash, expires_at },
                Status::Claimed => ClaimState::Claimed,
            };
        Ok(NodeReceipt {
            wish: self.wish.clone(),
            owner: c.owner.clone(),
            generation: self.generation,
            control,
            claim,
        })
    }

    pub(super) async fn stop(mut self) {
        let _ = self.edge.kill().await;
        drop(self.stdin);
        if timeout(WAIT, self.gateway.wait()).await.is_err() {
            let _ = self.gateway.kill().await;
        }
    }
}
