//! The `openclaw` adapter (IA §6.7; spec 016 decision 25) — off unless three things hold:
//! (a) the controller's signed `runtime_flags.openclaw_allowed` (the supervisor refuses intake
//! without it), (b) IA §6.7's constraints — a mapped version ≥ 2026.10.6, rootless Docker, the
//! gateway config below — and (c) the security probes: `/healthz` and `/readyz`,
//! `openclaw security audit --json` without critical findings, `openclaw sandbox explain --json`
//! showing the sandbox on — before every task (and re-checked by the health timer). Any failure:
//! `runtime.unhealthy` and the task is refused.
//!
//! One Gateway per instance, started by this adapter as uid `agent` (a process it did not start is
//! never trusted with the token), loopback-only with a per-boot token, no channel, config reload
//! off, its config where `agent` can read but not write, the Docker sandbox for everything, no
//! agent-to-agent, skills only from the release, the model providers at the relay (the alias run
//! `openclaw`: the Gateway serves one run at a time, so the supervisor runs one `OpenClaw` task at
//! a time), the `ever` MCP server through `mcp-serve`. The Gateway's workspace is the task's
//! worktree (it restarts when the task changes). A task is the session `task:<task_id>` over the
//! Gateway's WebSocket protocol (v4); follow-up messages are runs of their own, waited for.
//! `OpenClaw`'s memory flush is off and the brief says its memory files are not kept, until
//! `memory_write` exists (spec 016 decision 30).

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use base64::Engine as _;
use ever_one_instance_proto::routes::RuntimeKind;
use futures_util::{SinkExt as _, StreamExt as _};
use ring::signature::KeyPair as _;
use serde_json::{Value, json};
use tokio::sync::{mpsc, watch};
use tokio::time::Instant;
use tokio_tungstenite::tungstenite::Message;

use super::claude_code::{Compat, compat};
use super::process::Harness;
use super::{
    AdapterCapabilities, AdapterError, AdapterEvent, AdapterHealth, AttachMode, CompatStatus,
    EventStream, HealthCheck, InstallReport, MessageDelivery, MidRunMessages, ReleaseCtx,
    RunHandle, RunId, RunMessage, RuntimeAdapter, SandboxKind, SessionAttach, StopMode,
    StopOutcome, TaskSpec, fingerprint,
};
use crate::launcher::{LaunchSpec, Launcher};

/// The `OpenClaw` versions this adapter has mapped (≥ 2026.10.6, IA §6.7).
pub const COMPAT: &[Compat] = &[Compat {
    min: (2026, 10, 6),
    max: (2026, 11, 0),
    protocol: "gateway-ws/4",
}];

/// How often the probes run again (IA §6.7: at start and weekly).
pub const PROBE_EVERY: Duration = Duration::from_hours(7 * 24);

static CAPABILITIES: AdapterCapabilities = AdapterCapabilities {
    streaming_events: true,
    mid_run_messages: MidRunMessages::Native,
    resume: true,
    pre_tool_policy: true,
    mcp: true,
    native_skills: true,
    sandbox: SandboxKind::RootlessDocker,
    interactive_takeover: false,
    providers: &["anthropic", "openai"],
};

/// Runs a command as the harness user and returns `(exit code, stdout)` (the probes).
#[async_trait]
pub trait CommandRunner: Send + Sync + 'static {
    /// Runs `argv`.
    async fn run(&self, argv: &[String]) -> anyhow::Result<(i32, String)>;
}

/// Runs probes through the launcher.
pub struct LauncherRunner {
    /// The launcher.
    pub launcher: Arc<dyn Launcher>,
    /// The environment (HOME, PATH, `OPENCLAW_CONFIG_PATH`).
    pub env: Vec<(String, String)>,
    /// Working directory.
    pub cwd: PathBuf,
}

#[async_trait]
impl CommandRunner for LauncherRunner {
    async fn run(&self, argv: &[String]) -> anyhow::Result<(i32, String)> {
        // A probe that hangs fails rather than holding the task (or the health timer).
        self.launcher
            .capture(
                LaunchSpec {
                    name: format!(
                        "openclaw_probe_{}",
                        ulid::Ulid::new().to_string().to_lowercase()
                    ),
                    argv: argv.to_vec(),
                    cwd: self.cwd.clone(),
                    env: self.env.clone(),
                },
                Duration::from_secs(60),
            )
            .await
    }
}

/// The adapter's configuration.
#[derive(Debug, Clone)]
pub struct OpenClawOptions {
    /// `openclaw`.
    pub binary: PathBuf,
    /// `docker` (rootless, the user's).
    pub docker: PathBuf,
    /// `ever-instance-agent`.
    pub agent_bin: PathBuf,
    /// `/srv/agent/runtime/openclaw/openclaw.json` (the supervisor writes it, `agent` reads it).
    pub config_path: PathBuf,
    /// The skills directory of the release (`/srv/agent/runtime/openclaw/skills`).
    pub skills_dir: PathBuf,
    /// The workspace before the first task (`/srv/work`); each task's is its worktree.
    pub workspace: PathBuf,
    /// The Gateway's and the probes' environment (`PATH`, `HOME`, `agent`'s rootless Docker).
    pub env: Vec<(String, String)>,
    /// A Gateway this adapter does not start (the protocol fakes in tests): trusted on the port.
    pub external_gateway: bool,
    /// The relay's `host:port`.
    pub relay: String,
    /// The Gateway's loopback port.
    pub port: u16,
}

/// The probes' result.
#[derive(Debug, Clone)]
pub struct ProbeReport {
    /// All passed.
    pub ok: bool,
    /// The version found.
    pub version: String,
    /// Each check.
    pub checks: Vec<HealthCheck>,
    at: Instant,
}

/// Evaluates the recorded outputs of the probes (pure; golden-tested with the pinned version's
/// output shapes).
#[must_use]
pub fn evaluate(
    version: &str,
    docker_security: &str,
    audit: &str,
    explain: &str,
    healthz: bool,
    readyz: bool,
) -> Vec<HealthCheck> {
    let check = |name: &str, ok: bool, detail: String| HealthCheck {
        name: name.into(),
        ok,
        detail,
    };
    let mapped = compat(COMPAT, version);
    let audit_v: Value = serde_json::from_str(audit).unwrap_or(Value::Null);
    let critical = audit_v["summary"]["critical"].as_u64();
    let warn = audit_v["summary"]["warn"].as_u64().unwrap_or(0);
    let explain_v: Value = serde_json::from_str(explain).unwrap_or(Value::Null);
    let sandbox = &explain_v["sandbox"];
    let sandboxed = sandbox["mode"].as_str().is_some_and(|m| m != "off")
        && sandbox["sessionIsSandboxed"].as_bool() == Some(true);
    vec![
        check(
            "version",
            mapped.is_some(),
            if mapped.is_some() {
                version.to_owned()
            } else {
                format!("{version} is not in the compat table (≥ 2026.10.6)")
            },
        ),
        check(
            "rootless_docker",
            docker_security.contains("rootless"),
            "docker info: security options".into(),
        ),
        check(
            "security_audit",
            critical == Some(0),
            critical.map_or_else(
                || "no audit summary".into(),
                |c| format!("{c} critical, {warn} warning finding(s)"),
            ),
        ),
        check(
            "sandbox",
            sandboxed,
            format!("mode {}", sandbox["mode"].as_str().unwrap_or("unknown")),
        ),
        check("healthz", healthz, String::new()),
        check("readyz", readyz, String::new()),
    ]
}

/// The Gateway config (IA §6.7's keys; strict JSON5 accepts plain JSON).
#[must_use]
pub fn gateway_config(
    opts: &OpenClawOptions,
    token: &str,
    servers: &BTreeMap<String, Vec<String>>,
    models: &BTreeMap<String, Vec<String>>,
    workspace: &std::path::Path,
) -> Value {
    let bin = opts.agent_bin.display().to_string();
    let mut mcp = serde_json::Map::new();
    mcp.insert(
        "ever".into(),
        json!({ "command": bin, "args": ["mcp-serve", "--run", "openclaw"], "transport": "stdio" }),
    );
    for (name, command) in servers {
        if name == "ever" {
            continue;
        }
        let mut args = vec![
            "mcp-exec".to_owned(),
            name.clone(),
            "--run".to_owned(),
            "openclaw".to_owned(),
            "--".to_owned(),
        ];
        args.extend(command.iter().cloned());
        mcp.insert(
            name.clone(),
            json!({ "command": bin, "args": args, "transport": "stdio" }),
        );
    }
    let model_entries = |provider: &str| -> Vec<Value> {
        let mut ids: Vec<String> = models
            .values()
            .flatten()
            .filter_map(|m| {
                m.split_once('/')
                    .filter(|(p, _)| *p == provider)
                    .map(|(_, id)| id.to_owned())
            })
            .collect();
        ids.sort();
        ids.dedup();
        ids.into_iter()
            .map(|id| json!({ "id": id, "name": id, "input": ["text"] }))
            .collect()
    };
    let primary = models
        .get("code")
        .and_then(|l| l.first())
        .map(|m| {
            m.replacen("anthropic/", "ever-anthropic/", 1)
                .replacen("openai/", "ever-openai/", 1)
        })
        .unwrap_or_default();
    json!({
        "gateway": {
            "mode": "local",
            "bind": "loopback",
            "port": opts.port,
            "auth": { "mode": "token", "token": token },
            "controlUi": { "enabled": false },
            "reload": { "mode": "off" }
        },
        "agents": {
            "defaults": {
                "workspace": workspace.display().to_string(),
                "sandbox": { "mode": "all", "backend": "docker", "workspaceAccess": "rw" },
                "model": { "primary": primary },
                "compaction": { "memoryFlush": { "enabled": false } },
                "skipBootstrap": true
            }
        },
        "tools": {
            "agentToAgent": { "enabled": false },
            "deny": ["sessions_spawn", "sessions_send"]
        },
        "skills": {
            "allowBundled": [],
            "load": { "extraDirs": [opts.skills_dir.display().to_string()] }
        },
        "mcp": { "servers": mcp },
        "models": {
            "mode": "merge",
            "providers": {
                "ever-anthropic": {
                    "baseUrl": format!("http://{}/anthropic/r/openclaw", opts.relay),
                    "apiKey": crate::relay::LOCAL_KEY,
                    "api": "anthropic-messages",
                    "models": model_entries("anthropic")
                },
                "ever-openai": {
                    "baseUrl": format!("http://{}/openai/r/openclaw/v1", opts.relay),
                    "apiKey": crate::relay::LOCAL_KEY,
                    "api": "openai-responses",
                    "models": model_entries("openai")
                }
            }
        }
    })
}

/// Maps Gateway `agent` / `chat` events of one run to adapter events; `Some(code)` once the run
/// ended.
#[derive(Debug, Default)]
pub struct GatewayMapper {
    turn: u32,
}

impl GatewayMapper {
    /// One `event` frame's `(event, payload)`.
    pub fn map(&mut self, event: &str, p: &Value) -> (Vec<AdapterEvent>, Option<Option<i32>>) {
        let mut out = Vec::new();
        let data = &p["data"];
        match (event, p["stream"].as_str()) {
            ("agent", Some("lifecycle")) => match data["phase"].as_str() {
                Some("start") => {
                    self.turn += 1;
                    out.push(AdapterEvent::TurnStarted { turn: self.turn });
                }
                Some("end") => {
                    out.push(AdapterEvent::TurnEnded { turn: self.turn });
                    out.push(AdapterEvent::Idle);
                }
                Some("error") => out.push(AdapterEvent::Error {
                    kind: "lifecycle".into(),
                    retryable: true,
                    fingerprint: fingerprint(
                        "lifecycle",
                        None,
                        data["error"].as_str().unwrap_or_default(),
                    ),
                    message: crate::redact::redact(
                        data["error"].as_str().unwrap_or("lifecycle error"),
                    ),
                }),
                _ => {}
            },
            ("agent", Some("tool")) => {
                let name = data["name"].as_str().unwrap_or_default().to_owned();
                match data["phase"].as_str() {
                    Some("start") => out.push(AdapterEvent::ToolCall {
                        name,
                        summary: data["args"]["command"]
                            .as_str()
                            .or_else(|| data["args"]["path"].as_str())
                            .map(|c| crate::redact::redact(c).chars().take(120).collect())
                            .unwrap_or_default(),
                    }),
                    Some("result" | "end") => out.push(AdapterEvent::ToolResult {
                        name,
                        ok: data["isError"].as_bool() != Some(true),
                    }),
                    _ => {}
                }
            }
            ("agent", Some("assistant")) => {
                // `text` is the reply so far, `delta` what this event added.
                let chars = data["delta"]
                    .as_str()
                    .or_else(|| data["text"].as_str())
                    .map_or(0, |t| t.chars().count());
                out.push(AdapterEvent::AssistantText {
                    chars: u32::try_from(chars).unwrap_or(u32::MAX),
                });
            }
            // `ChatEventSchema` (protocol 4): `state` is `status`, `delta`, `final`, `aborted` or
            // `error`, the error's fields beside it.
            ("chat", _) => match p["state"].as_str() {
                Some("final") => return (out, Some(Some(0))),
                Some("aborted") => return (out, Some(None)),
                Some("error") => {
                    let message = p["errorMessage"]
                        .as_str()
                        .unwrap_or("chat error")
                        .to_owned();
                    out.push(AdapterEvent::Error {
                        kind: p["errorKind"].as_str().unwrap_or("chat").to_owned(),
                        retryable: p["errorKind"] != "refusal"
                            && p["errorKind"] != "context_length",
                        fingerprint: fingerprint("chat", None, &message),
                        message: crate::redact::redact(&message),
                    });
                    return (out, Some(Some(1)));
                }
                _ => {}
            },
            _ => {}
        }
        (out, None)
    }
}

/// The `connect` request (protocol 4) with the device signature over the challenge.
#[must_use]
pub fn connect_request(
    key: &ring::signature::Ed25519KeyPair,
    token: &str,
    nonce: &str,
    signed_at_ms: i64,
) -> Value {
    let b64 = |b: &[u8]| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(b);
    let public = key.public_key().as_ref();
    let device_id = hex::encode(ring::digest::digest(&ring::digest::SHA256, public).as_ref());
    let (client_id, mode, role, scopes) = (
        "gateway-client",
        "backend",
        "operator",
        "operator.read,operator.write",
    );
    let payload = format!(
        "v3|{device_id}|{client_id}|{mode}|{role}|{scopes}|{signed_at_ms}|{token}|{nonce}|linux|server"
    );
    json!({
        "type": "req",
        "id": "connect",
        "method": "connect",
        "params": {
            "minProtocol": 4,
            "maxProtocol": 4,
            "client": { "id": client_id, "version": crate::VERSION, "platform": "linux", "deviceFamily": "server", "mode": mode },
            "role": role,
            "scopes": ["operator.read", "operator.write"],
            "caps": ["tool-events"],
            "auth": { "token": token },
            "device": {
                "id": device_id,
                "publicKey": b64(public),
                "signature": b64(key.sign(payload.as_bytes()).as_ref()),
                "signedAt": signed_at_ms,
                "nonce": nonce
            }
        }
    })
}

struct Live {
    session_key: String,
    events: Option<mpsc::Receiver<AdapterEvent>>,
    outbox: mpsc::Sender<Value>,
    exited: watch::Receiver<bool>,
}

/// The release's MCP servers and model classes.
type ReleaseInputs = (BTreeMap<String, Vec<String>>, BTreeMap<String, Vec<String>>);

/// The adapter.
pub struct OpenClawAdapter {
    opts: OpenClawOptions,
    launcher: Arc<dyn Launcher>,
    runner: Arc<dyn CommandRunner>,
    token: String,
    device: Arc<ring::signature::Ed25519KeyPair>,
    /// The Gateway this adapter started, and the workspace its config names.
    gateway: tokio::sync::Mutex<Option<(Harness, PathBuf)>>,
    probes: Mutex<Option<ProbeReport>>,
    runs: Mutex<HashMap<RunId, Live>>,
    /// The release's MCP servers and model classes (the config is rendered per task).
    release: Mutex<ReleaseInputs>,
    http: reqwest::Client,
}

impl std::fmt::Debug for OpenClawAdapter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OpenClawAdapter").finish_non_exhaustive()
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

fn random_token() -> String {
    let mut buf = [0u8; 32];
    let _ = ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut buf);
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(buf)
}

impl OpenClawAdapter {
    /// An adapter; `runner` runs the probes (the launcher in production).
    ///
    /// # Errors
    /// The device key cannot be generated.
    pub fn new(
        opts: OpenClawOptions,
        launcher: Arc<dyn Launcher>,
        runner: Arc<dyn CommandRunner>,
    ) -> anyhow::Result<Self> {
        let pkcs8 =
            ring::signature::Ed25519KeyPair::generate_pkcs8(&ring::rand::SystemRandom::new())
                .map_err(|_| anyhow::anyhow!("the device key"))?;
        let device = ring::signature::Ed25519KeyPair::from_pkcs8(pkcs8.as_ref())
            .map_err(|_| anyhow::anyhow!("the device key"))?;
        Ok(Self {
            opts,
            launcher,
            runner,
            token: random_token(),
            device: Arc::new(device),
            gateway: tokio::sync::Mutex::new(None),
            probes: Mutex::new(None),
            runs: Mutex::new(HashMap::new()),
            release: Mutex::new((BTreeMap::new(), BTreeMap::new())),
            http: reqwest::Client::builder()
                .timeout(Duration::from_secs(10))
                .build()
                .unwrap_or_default(),
        })
    }

    fn base(&self) -> String {
        format!("http://127.0.0.1:{}", self.opts.port)
    }

    async fn http_ok(&self, path: &str) -> bool {
        self.http
            .get(format!("{}{path}", self.base()))
            .send()
            .await
            .is_ok_and(|r| r.status().is_success())
    }

    /// Runs every probe (IA §6.7).
    pub async fn probe(&self) -> ProbeReport {
        let bin = self.opts.binary.display().to_string();
        let run = |argv: Vec<String>| async move {
            self.runner
                .run(&argv)
                .await
                .map(|(_, out)| out)
                .unwrap_or_default()
        };
        let version = run(vec![bin.clone(), "--version".into()]).await;
        let docker = run(vec![
            self.opts.docker.display().to_string(),
            "info".into(),
            "--format".into(),
            "{{json .SecurityOptions}}".into(),
        ])
        .await;
        let audit = run(vec![
            bin.clone(),
            "security".into(),
            "audit".into(),
            "--json".into(),
        ])
        .await;
        let explain = run(vec![
            bin,
            "sandbox".into(),
            "explain".into(),
            "--json".into(),
        ])
        .await;
        let (healthz, readyz) = (
            self.http_ok("/healthz").await,
            self.http_ok("/readyz").await,
        );
        let checks = evaluate(version.trim(), &docker, &audit, &explain, healthz, readyz);
        let report = ProbeReport {
            ok: checks.iter().all(|c| c.ok),
            version: version.trim().to_owned(),
            checks,
            at: Instant::now(),
        };
        if !report.ok {
            tracing::warn!(checks = ?report.checks, "openclaw: the security probes failed");
        }
        *lock(&self.probes) = Some(report.clone());
        report
    }

    /// Writes the config for `workspace` (the supervisor's file; `agent` only reads it).
    fn render(&self, workspace: &std::path::Path) -> Result<(), AdapterError> {
        let (servers, models) = lock(&self.release).clone();
        let config = gateway_config(&self.opts, &self.token, &servers, &models, workspace);
        let path = &self.opts.config_path;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| AdapterError::Spawn(e.to_string()))?;
        }
        // It holds the Gateway's token: `agent` (group `agentsock`) reads it, nobody else does.
        let bytes = serde_json::to_vec_pretty(&config).unwrap_or_default();
        #[cfg(unix)]
        {
            use std::io::Write as _;
            use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
            let mut f = std::fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(0o640)
                .open(path)
                .map_err(|e| AdapterError::Spawn(e.to_string()))?;
            // An existing file keeps its mode through `open`: narrow it before the token lands.
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o640))
                .map_err(|e| AdapterError::Spawn(e.to_string()))?;
            crate::launcher::shared_with_harness(path, 0o640);
            f.write_all(&bytes)
                .map_err(|e| AdapterError::Spawn(e.to_string()))
        }
        #[cfg(not(unix))]
        {
            std::fs::write(path, bytes).map_err(|e| AdapterError::Spawn(e.to_string()))
        }
    }

    /// The Gateway for `workspace`: the one this adapter started (restarted when the workspace
    /// changes, config reload being off), never a process it did not start.
    async fn ensure_gateway(&self, workspace: &std::path::Path) -> Result<(), AdapterError> {
        let mut gateway = self.gateway.lock().await;
        if self.opts.external_gateway {
            self.render(workspace)?;
            return if self.http_ok("/readyz").await {
                Ok(())
            } else {
                Err(AdapterError::Spawn(
                    "the OpenClaw gateway is not ready".into(),
                ))
            };
        }
        match gateway.as_ref() {
            Some((g, ws)) if g.exited().is_none() && ws == workspace => return Ok(()),
            Some((g, _)) if g.exited().is_none() => {
                let _ = g.stop(StopMode::Interrupt).await;
            }
            Some(_) => {}
            // The first start after this process began: a Gateway an earlier supervisor started
            // still holds the port and an old token.
            None => self.launcher.stop("openclaw_gateway").await,
        }
        *gateway = None;
        if self.http_ok("/readyz").await {
            return Err(AdapterError::Refused(format!(
                "port {} answers, but not from a Gateway this runtime started",
                self.opts.port
            )));
        }
        self.render(workspace)?;
        let mut env = self.opts.env.clone();
        env.push((
            "OPENCLAW_CONFIG_PATH".into(),
            self.opts.config_path.display().to_string(),
        ));
        let (harness, _lines) = super::process::spawn(
            &*self.launcher,
            LaunchSpec {
                name: "openclaw_gateway".into(),
                argv: vec![
                    self.opts.binary.display().to_string(),
                    "gateway".into(),
                    "--port".into(),
                    self.opts.port.to_string(),
                ],
                cwd: workspace.to_path_buf(),
                env,
            },
        )
        .await
        .map_err(|e| AdapterError::Spawn(format!("{e:#}")))?;
        for _ in 0..60 {
            if harness.exited().is_some() {
                return Err(AdapterError::Spawn(format!(
                    "the OpenClaw gateway exited: {}",
                    harness.stderr_tail()
                )));
            }
            if self.http_ok("/readyz").await {
                *gateway = Some((harness, workspace.to_path_buf()));
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        let _ = harness.stop(StopMode::Kill).await;
        Err(AdapterError::Spawn(
            "the OpenClaw gateway did not become ready".into(),
        ))
    }
}

/// One run's WebSocket: handshake, `chat.send`, events until the run ends.
#[allow(
    clippy::too_many_arguments,
    clippy::too_many_lines,
    reason = "the loop's inputs; handshake, send, events in order"
)]
async fn run_loop(
    url: String,
    token: String,
    device: Arc<ring::signature::Ed25519KeyPair>,
    session_key: String,
    run_id: String,
    first: String,
    tx: mpsc::Sender<AdapterEvent>,
    mut outbox: mpsc::Receiver<Value>,
    exited: watch::Sender<bool>,
) {
    let mut code = None;
    let result: anyhow::Result<()> = async {
        let (mut ws, _) = tokio_tungstenite::connect_async(url.as_str()).await?;
        // connect.challenge → connect (signed) → hello-ok.
        let nonce = loop {
            let Some(Ok(Message::Text(t))) = ws.next().await else {
                anyhow::bail!("closed before the challenge")
            };
            let v: Value = serde_json::from_str(&t)?;
            if v["event"] == "connect.challenge" {
                break v["payload"]["nonce"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned();
            }
        };
        let signed_at = time::OffsetDateTime::now_utc().unix_timestamp() * 1000;
        ws.send(Message::Text(
            connect_request(&device, &token, &nonce, signed_at)
                .to_string()
                .into(),
        ))
        .await?;
        loop {
            let Some(Ok(Message::Text(t))) = ws.next().await else {
                anyhow::bail!("closed before hello")
            };
            let v: Value = serde_json::from_str(&t)?;
            if v["type"] == "res" && v["id"] == "connect" {
                anyhow::ensure!(v["ok"] == true, "connect refused: {}", v["error"]);
                break;
            }
        }
        let _ = tx
            .send(AdapterEvent::Started {
                session: Some(session_key.clone()),
            })
            .await;
        let send = json!({ "type": "req", "id": format!("send-{run_id}"), "method": "chat.send",
            "params": { "sessionKey": session_key, "message": first, "idempotencyKey": run_id } });
        ws.send(Message::Text(send.to_string().into())).await?;
        let mut mapper = GatewayMapper::default();
        // The Gateway runs a follow-up (`queueMode: followup`) as a run of its own, its id the
        // request's idempotency key: the loop ends when every run it started has ended.
        let mut open: std::collections::HashSet<String> = std::iter::once(run_id.clone()).collect();
        loop {
            tokio::select! {
                frame = ws.next() => {
                    let Some(Ok(frame)) = frame else { break };
                    let Message::Text(t) = frame else { continue };
                    let Ok(v) = serde_json::from_str::<Value>(&t) else { continue };
                    // A follow-up the Gateway refused never runs: it is not waited for.
                    if v["type"] == "res" && v["ok"] == false
                        && let Some(key) = v["id"].as_str().and_then(|id| id.strip_prefix("msg-"))
                    {
                        open.remove(key);
                        if open.is_empty() {
                            code = Some(0);
                            break;
                        }
                        continue;
                    }
                    if v["type"] != "event" {
                        continue;
                    }
                    let p = &v["payload"];
                    let Some(rid) = p["runId"].as_str() else { continue };
                    if !open.contains(rid) {
                        continue;
                    }
                    let (events, end) = mapper.map(v["event"].as_str().unwrap_or_default(), p);
                    for e in events {
                        let _ = tx.send(e).await;
                    }
                    if let Some(c) = end {
                        open.remove(rid);
                        if c != Some(0) || open.is_empty() {
                            code = c;
                            break;
                        }
                    }
                }
                req = outbox.recv() => {
                    let Some(req) = req else { break };
                    if req["method"] == "chat.send"
                        && let Some(key) = req["params"]["idempotencyKey"].as_str()
                    {
                        open.insert(key.to_owned());
                    }
                    ws.send(Message::Text(req.to_string().into())).await?;
                }
            }
        }
        Ok(())
    }
    .await;
    if let Err(error) = result {
        let message = format!("{error:#}");
        let _ = tx
            .send(AdapterEvent::Error {
                kind: "protocol".into(),
                retryable: true,
                fingerprint: fingerprint("protocol", None, &message),
                message,
            })
            .await;
    }
    let _ = tx.send(AdapterEvent::Exited { code, signal: None }).await;
    let _ = exited.send(true);
}

#[async_trait]
impl RuntimeAdapter for OpenClawAdapter {
    fn kind(&self) -> RuntimeKind {
        RuntimeKind::Openclaw
    }

    fn capabilities(&self) -> &AdapterCapabilities {
        &CAPABILITIES
    }

    async fn install(&self, release: &ReleaseCtx) -> Result<InstallReport, AdapterError> {
        *lock(&self.release) = (release.mcp_servers.clone(), release.models.clone());
        // The probes read the config before any task: the default workspace until then.
        self.render(&self.opts.workspace)?;
        Ok(InstallReport {
            rendered: vec![self.opts.config_path.clone()],
        })
    }

    async fn start_task(&self, spec: TaskSpec) -> Result<RunHandle, AdapterError> {
        self.ensure_gateway(&spec.workdir).await?;
        // IA §6.7: the probes gate every task (a Gateway or config that changed since the last
        // task is seen before it gets work).
        let report = self.probe().await;
        if compat(COMPAT, &report.version).is_none() {
            return Err(AdapterError::Incompatible(report.version));
        }
        if !report.ok {
            let failed: Vec<String> = report
                .checks
                .iter()
                .filter(|c| !c.ok)
                .map(|c| c.name.clone())
                .collect();
            return Err(AdapterError::Refused(format!(
                "security probes failed: {}",
                failed.join(", ")
            )));
        }
        let session_key = format!("task:{}", spec.task_id);
        let first = format!(
            "{}\n\nYour own memory files are not kept between tasks on this machine: do not write or commit them; record what must last with ever.task_done's summary.",
            spec.brief.first_message
        );
        let (tx, rx) = mpsc::channel(512);
        let (out_tx, out_rx) = mpsc::channel(16);
        let (exited_tx, exited_rx) = watch::channel(false);
        tokio::spawn(run_loop(
            format!("ws://127.0.0.1:{}", self.opts.port),
            self.token.clone(),
            self.device.clone(),
            session_key.clone(),
            spec.run_id.clone(),
            first,
            tx,
            out_rx,
            exited_tx,
        ));
        lock(&self.runs).insert(
            spec.run_id.clone(),
            Live {
                session_key: session_key.clone(),
                events: Some(rx),
                outbox: out_tx,
                exited: exited_rx,
            },
        );
        Ok(RunHandle {
            run_id: spec.run_id.clone(),
            pid: None,
            session: Some(session_key),
            tmux_target: format!("run-{}:0", spec.run_id),
        })
    }

    async fn send_message(
        &self,
        run: &RunId,
        msg: RunMessage,
    ) -> Result<MessageDelivery, AdapterError> {
        let (key, outbox) = lock(&self.runs)
            .get(run)
            .map(|l| (l.session_key.clone(), l.outbox.clone()))
            .ok_or_else(|| AdapterError::UnknownRun(run.clone()))?;
        let idem = ulid::Ulid::new().to_string();
        let req = json!({ "type": "req", "id": format!("msg-{idem}"), "method": "chat.send",
            "params": { "sessionKey": key, "message": msg.render(), "idempotencyKey": idem, "queueMode": "followup" } });
        outbox
            .send(req)
            .await
            .map_err(|_| AdapterError::UnknownRun(run.clone()))?;
        Ok(MessageDelivery::QueuedForTurnBoundary)
    }

    fn stream_events(&self, run: &RunId) -> Result<EventStream, AdapterError> {
        let rx = lock(&self.runs)
            .get_mut(run)
            .and_then(|r| r.events.take())
            .ok_or_else(|| AdapterError::UnknownRun(run.clone()))?;
        Ok(Box::pin(futures_util::stream::unfold(
            rx,
            |mut rx| async move { rx.recv().await.map(|e| (e, rx)) },
        )))
    }

    async fn attach_session(
        &self,
        run: &RunId,
        _mode: AttachMode,
    ) -> Result<SessionAttach, AdapterError> {
        if !lock(&self.runs).contains_key(run) {
            return Err(AdapterError::UnknownRun(run.clone()));
        }
        Ok(SessionAttach {
            tmux_socket: PathBuf::from("/run/ever-instance-agent/tmux/agent.sock"),
            target: format!("run-{run}:0"),
            takeover_cmd: None,
            takeover_env: Vec::new(),
        })
    }

    async fn stop(&self, run: &RunId, mode: StopMode) -> Result<StopOutcome, AdapterError> {
        let Some((key, outbox, mut exited)) = lock(&self.runs)
            .get(run)
            .map(|l| (l.session_key.clone(), l.outbox.clone(), l.exited.clone()))
        else {
            return Err(AdapterError::UnknownRun(run.clone()));
        };
        if *exited.borrow() {
            lock(&self.runs).remove(run);
            return Ok(StopOutcome::AlreadyExited);
        }
        // The session's active run, whichever it is (a follow-up is a run of its own), and the
        // follow-ups still queued.
        let abort = json!({ "type": "req", "id": format!("abort-{run}"), "method": "chat.abort", "params": { "sessionKey": key, "discardPendingInput": true } });
        if let StopMode::AtTurnBoundary { grace } = mode
            && tokio::time::timeout(grace, exited.changed()).await.is_ok()
        {
            lock(&self.runs).remove(run);
            return Ok(StopOutcome::Stopped { session: Some(key) });
        }
        let _ = outbox.send(abort).await;
        let _ = tokio::time::timeout(Duration::from_secs(10), exited.changed()).await;
        lock(&self.runs).remove(run);
        Ok(StopOutcome::Stopped { session: Some(key) })
    }

    async fn health(&self) -> AdapterHealth {
        let report = lock(&self.probes).clone();
        let report = match report {
            // A failing report is re-checked after a minute; a passing one weekly.
            Some(r)
                if (r.ok && r.at.elapsed() < PROBE_EVERY)
                    || (!r.ok && r.at.elapsed() < Duration::from_secs(60)) =>
            {
                r
            }
            _ => self.probe().await,
        };
        AdapterHealth {
            ok: report.ok,
            compat: if compat(COMPAT, &report.version).is_some() {
                CompatStatus::Supported
            } else if report.version.is_empty() {
                CompatStatus::Missing
            } else {
                CompatStatus::Unsupported
            },
            version: report.version,
            detail: report.checks,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::path::PathBuf;

    use serde_json::json;

    use super::{GatewayMapper, OpenClawOptions, connect_request, evaluate, gateway_config};
    use crate::adapters::AdapterEvent;

    const AUDIT_CLEAN: &str = r#"{"ts":1793000000000,"summary":{"critical":0,"warn":1,"info":3},"findings":[{"checkId":"gateway.bind","severity":"info","title":"loopback"}]}"#;
    const AUDIT_CRITICAL: &str = r#"{"ts":1793000000000,"summary":{"critical":1,"warn":0,"info":0},"findings":[{"checkId":"sandbox.off","severity":"critical","title":"sandbox disabled"}]}"#;
    const EXPLAIN_ON: &str = r#"{"agentId":"main","sessionKey":"agent:main:main","sandbox":{"mode":"all","scope":"agent","backend":"docker","workspaceAccess":"rw","sessionIsSandboxed":true}}"#;
    const EXPLAIN_OFF: &str =
        r#"{"agentId":"main","sandbox":{"mode":"off","sessionIsSandboxed":false}}"#;

    #[test]
    fn the_probes_gate_the_runtime() {
        let ok = evaluate(
            "OpenClaw 2026.10.6 (abc123)",
            "[\"name=seccomp\",\"name=rootless\"]",
            AUDIT_CLEAN,
            EXPLAIN_ON,
            true,
            true,
        );
        assert!(ok.iter().all(|c| c.ok), "{ok:?}");
        let cases = [
            evaluate(
                "OpenClaw 2026.10.5",
                "rootless",
                AUDIT_CLEAN,
                EXPLAIN_ON,
                true,
                true,
            ),
            evaluate(
                "OpenClaw 2026.10.6",
                "[\"name=seccomp\"]",
                AUDIT_CLEAN,
                EXPLAIN_ON,
                true,
                true,
            ),
            evaluate(
                "OpenClaw 2026.10.6",
                "rootless",
                AUDIT_CRITICAL,
                EXPLAIN_ON,
                true,
                true,
            ),
            evaluate(
                "OpenClaw 2026.10.6",
                "rootless",
                AUDIT_CLEAN,
                EXPLAIN_OFF,
                true,
                true,
            ),
            evaluate(
                "OpenClaw 2026.10.6",
                "rootless",
                AUDIT_CLEAN,
                EXPLAIN_ON,
                false,
                true,
            ),
            evaluate(
                "OpenClaw 2026.10.6",
                "rootless",
                "not json",
                EXPLAIN_ON,
                true,
                true,
            ),
        ];
        for (i, checks) in cases.iter().enumerate() {
            assert!(
                checks.iter().any(|c| !c.ok),
                "case {i} must fail: {checks:?}"
            );
        }
    }

    #[test]
    fn the_gateway_config_keeps_every_door_shut() {
        let opts = OpenClawOptions {
            binary: "openclaw".into(),
            docker: "docker".into(),
            agent_bin: "/usr/local/bin/ever-instance-agent".into(),
            config_path: "/srv/agent/runtime/openclaw/openclaw.json".into(),
            skills_dir: "/srv/agent/runtime/openclaw/skills".into(),
            workspace: "/srv/work".into(),
            env: Vec::new(),
            external_gateway: false,
            relay: "127.0.0.1:8787".into(),
            port: 18789,
        };
        let mut models = BTreeMap::new();
        models.insert(
            "code".to_owned(),
            vec![
                "anthropic/claude-sonnet-5-5".to_owned(),
                "openai/gpt-5-codex".to_owned(),
            ],
        );
        let c = gateway_config(
            &opts,
            "tok",
            &BTreeMap::new(),
            &models,
            &PathBuf::from("/srv/work/tsk_1/acme__web"),
        );
        assert_eq!(c["gateway"]["bind"], "loopback");
        assert_eq!(c["gateway"]["auth"]["token"], "tok");
        assert!(c.get("channels").is_none(), "no channel at all");
        assert_eq!(c["agents"]["defaults"]["sandbox"]["mode"], "all");
        assert_eq!(c["tools"]["agentToAgent"]["enabled"], false);
        assert_eq!(
            c["skills"]["allowBundled"],
            json!([]),
            "an array (strict schema)"
        );
        assert_eq!(c["gateway"]["reload"]["mode"], "off");
        assert_eq!(
            c["agents"]["defaults"]["workspace"],
            "/srv/work/tsk_1/acme__web"
        );
        assert_eq!(
            c["agents"]["defaults"]["compaction"]["memoryFlush"]["enabled"],
            false
        );
        assert_eq!(c["mcp"]["servers"]["ever"]["args"][0], "mcp-serve");
        assert_eq!(
            c["models"]["providers"]["ever-anthropic"]["baseUrl"],
            "http://127.0.0.1:8787/anthropic/r/openclaw"
        );
        assert_eq!(
            c["agents"]["defaults"]["model"]["primary"],
            "ever-anthropic/claude-sonnet-5-5"
        );
    }

    /// The golden mapping of a run's Gateway events (protocol 4, `openclaw` 2026.10.6 schemas).
    #[test]
    fn a_recorded_run_maps_to_its_golden_events() {
        let lines = include_str!("../../tests/fixtures/openclaw/gateway-2026.10.jsonl");
        let golden: Vec<AdapterEvent> = serde_json::from_str(include_str!(
            "../../tests/fixtures/openclaw/gateway-2026.10.golden.json"
        ))
        .unwrap();
        let mut m = GatewayMapper::default();
        let mut events = Vec::new();
        let mut ended = None;
        for line in lines.lines() {
            let frame: serde_json::Value = serde_json::from_str(line).unwrap();
            let (e, end) = m.map(frame["event"].as_str().unwrap(), &frame["payload"]);
            events.extend(e);
            if end.is_some() {
                ended = end;
            }
        }
        assert_eq!(
            events,
            golden,
            "{}",
            serde_json::to_string_pretty(&events).unwrap()
        );
        assert_eq!(ended, Some(Some(0)), "`state: final` ends the run");
        let (e, end) = m.map(
            "chat",
            &json!({"runId": "r", "sessionKey": "k", "seq": 1, "state": "error",
                "errorMessage": "context too long", "errorKind": "context_length"}),
        );
        assert_eq!(end, Some(Some(1)));
        assert!(
            matches!(&e[0], AdapterEvent::Error { kind, retryable: false, .. } if kind == "context_length")
        );
    }

    #[test]
    fn gateway_events_map_and_the_connect_is_signed() {
        let mut m = GatewayMapper::default();
        assert_eq!(
            m.map(
                "agent",
                &json!({"runId": "r", "stream": "lifecycle", "data": {"phase": "start"}})
            )
            .0,
            vec![AdapterEvent::TurnStarted { turn: 1 }]
        );
        assert_eq!(
            m.map(
                "agent",
                &json!({"runId": "r", "stream": "tool", "data": {"phase": "start", "name": "exec"}})
            )
            .0,
            vec![AdapterEvent::ToolCall {
                name: "exec".into(),
                summary: String::new()
            }],
            "no arguments, no summary"
        );
        assert_eq!(
            m.map("agent", &json!({"runId": "r", "stream": "tool", "data": {"phase": "result", "name": "exec", "isError": true}})).0,
            vec![AdapterEvent::ToolResult { name: "exec".into(), ok: false }]
        );
        assert_eq!(
            m.map(
                "chat",
                &json!({"runId": "r", "sessionKey": "task:t1", "seq": 9, "state": "final"})
            )
            .1,
            Some(Some(0))
        );
        let pkcs8 =
            ring::signature::Ed25519KeyPair::generate_pkcs8(&ring::rand::SystemRandom::new())
                .unwrap();
        let key = ring::signature::Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).unwrap();
        let req = connect_request(&key, "tok", "n1", 1_793_000_000_000);
        assert_eq!(req["params"]["minProtocol"], 4);
        assert_eq!(req["params"]["device"]["nonce"], "n1");
        assert_eq!(req["params"]["device"]["id"].as_str().unwrap().len(), 64);
        // The Gateway rebuilds the v3 payload from the request's own fields (platform and device
        // family lower-cased) and checks the signature against it: so must this.
        let p = &req["params"];
        let text = |v: &serde_json::Value| v.as_str().unwrap().to_owned();
        let scopes: Vec<String> = p["scopes"].as_array().unwrap().iter().map(text).collect();
        let payload = [
            "v3".to_owned(),
            text(&p["device"]["id"]),
            text(&p["client"]["id"]),
            text(&p["client"]["mode"]),
            text(&p["role"]),
            scopes.join(","),
            p["device"]["signedAt"].as_i64().unwrap().to_string(),
            text(&p["auth"]["token"]),
            text(&p["device"]["nonce"]),
            text(&p["client"]["platform"]).to_lowercase(),
            text(&p["client"]["deviceFamily"]).to_lowercase(),
        ]
        .join("|");
        let b64 = |v: &serde_json::Value| {
            use base64::Engine as _;
            base64::engine::general_purpose::URL_SAFE_NO_PAD
                .decode(v.as_str().unwrap())
                .unwrap()
        };
        ring::signature::UnparsedPublicKey::new(
            &ring::signature::ED25519,
            b64(&p["device"]["publicKey"]),
        )
        .verify(payload.as_bytes(), &b64(&p["device"]["signature"]))
        .expect("the signature covers what the Gateway rebuilds");
    }
}
