//! The `openhands` adapter (IA §6.8; spec 016 decision 24): the `OpenHands` agent-server (pinned
//! 1.55.1, `versions.lock.toml`) under rootless Docker on `127.0.0.1:3000` with a per-boot session
//! key. A task is a conversation created over REST with the brief, the workspace, the `ever` MCP
//! server and the LLM base URL at the relay's address as the container sees it; **confirmation
//! mode is on** and every confirmation is answered by the supervisor's pre-tool verdict (IA §7.4).
//! Events come from the conversation's WebSocket. Endpoint and event names are the pinned
//! version's (the compat table).

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use ever_one_instance_proto::routes::RuntimeKind;
use futures_util::StreamExt as _;
use serde_json::{Value, json};
use tokio::sync::{mpsc, watch};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;

use super::claude_code::{Compat, compat};
use super::{
    AdapterCapabilities, AdapterError, AdapterEvent, AdapterHealth, AttachMode, CompatStatus,
    EventStream, HealthCheck, InstallReport, MessageDelivery, MidRunMessages, ReleaseCtx,
    RunHandle, RunId, RunMessage, RuntimeAdapter, SandboxKind, SessionAttach, StopMode,
    StopOutcome, TaskSpec, ToolBus, fingerprint,
};
use crate::policy::ToolVerdict;

/// The agent-server versions this adapter has mapped.
pub const COMPAT: &[Compat] = &[Compat {
    min: (1, 55, 0),
    max: (1, 56, 0),
    protocol: "agent-server/1.55",
}];

static CAPABILITIES: AdapterCapabilities = AdapterCapabilities {
    streaming_events: true,
    mid_run_messages: MidRunMessages::Native,
    resume: true,
    pre_tool_policy: true,
    mcp: true,
    native_skills: false,
    sandbox: SandboxKind::RootlessDocker,
    interactive_takeover: false,
    providers: &["anthropic", "openai"],
};

/// How the agent-server container is started (rootless Docker, as `agent`).
#[derive(Clone)]
pub struct OpenHandsServer {
    /// The launcher.
    pub launcher: Arc<dyn crate::launcher::Launcher>,
    /// `docker`.
    pub docker: PathBuf,
    /// `image@sha256:…`.
    pub image: String,
    /// `-v` mounts (`/srv/work:/srv/work`, the binary, the run directory).
    pub mounts: Vec<String>,
    /// The published loopback port.
    pub port: u16,
    /// The environment of the `docker` commands (`agent`'s rootless daemon: `DOCKER_HOST`,
    /// `XDG_RUNTIME_DIR`, `PATH`).
    pub env: Vec<(String, String)>,
}

impl std::fmt::Debug for OpenHandsServer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OpenHandsServer")
            .field("image", &self.image)
            .finish_non_exhaustive()
    }
}

/// The adapter's configuration.
#[derive(Debug, Clone)]
pub struct OpenHandsOptions {
    /// `http://127.0.0.1:3000`.
    pub base_url: String,
    /// The per-boot session key (`SESSION_API_KEY` of the container).
    pub session_key: String,
    /// The relay as the container reaches it (`10.0.2.2:8787` under rootless Docker's slirp).
    pub relay_from_container: String,
    /// `ever-instance-agent` inside the container (mounted read-only).
    pub agent_bin: PathBuf,
    /// Start the container when it is not answering (`None`: managed elsewhere, tests).
    pub server: Option<OpenHandsServer>,
}

/// The state of one conversation's event stream.
#[derive(Debug, Default)]
pub struct EventMapper {
    turn: u32,
    turn_open: bool,
    /// Actions waiting for an observation: `id → (tool, arguments)`.
    pub pending: BTreeMap<String, (String, Value)>,
}

/// What the adapter must do after an event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Follow {
    /// Nothing.
    Nothing,
    /// Answer the pending confirmations.
    Confirm,
    /// The conversation finished.
    Finished,
}

fn text_of(content: &Value) -> usize {
    content
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|c| c["text"].as_str())
        .map(|t| t.chars().count())
        .sum()
}

impl EventMapper {
    /// One event of the conversation's WebSocket.
    pub fn map(&mut self, v: &Value) -> (Vec<AdapterEvent>, Follow) {
        let mut out = Vec::new();
        let mut follow = Follow::Nothing;
        match v["kind"].as_str() {
            Some("ConversationStateUpdateEvent") => {
                let status = if v["key"] == "execution_status" {
                    v["value"].as_str()
                } else if v["key"] == "full_state" {
                    v["value"]["execution_status"].as_str()
                } else {
                    None
                };
                match status {
                    Some("running") if !self.turn_open => {
                        self.turn += 1;
                        self.turn_open = true;
                        out.push(AdapterEvent::TurnStarted { turn: self.turn });
                    }
                    Some(s @ ("idle" | "finished" | "paused")) if self.turn_open => {
                        self.turn_open = false;
                        out.push(AdapterEvent::TurnEnded { turn: self.turn });
                        out.push(AdapterEvent::Idle);
                        if s == "finished" {
                            follow = Follow::Finished;
                        }
                    }
                    Some("finished") => follow = Follow::Finished,
                    Some("waiting_for_confirmation") => follow = Follow::Confirm,
                    Some(s @ ("error" | "stuck")) => out.push(AdapterEvent::Error {
                        kind: s.to_owned(),
                        retryable: s == "error",
                        fingerprint: fingerprint(s, None, ""),
                        message: format!("the conversation is {s}"),
                    }),
                    _ => {}
                }
            }
            Some("ActionEvent") if v["source"] == "agent" => {
                let tool = v["tool_name"].as_str().unwrap_or_default().to_owned();
                let args = v["tool_call"]["arguments"]
                    .as_str()
                    .and_then(|a| serde_json::from_str(a).ok())
                    .unwrap_or_else(|| v["action"].clone());
                // A file tool names its path; a terminal its command.
                let summary = args["path"]
                    .as_str()
                    .or_else(|| args["command"].as_str())
                    .map(|c| crate::redact::redact(c).chars().take(120).collect())
                    .unwrap_or_default();
                if let Some(id) = v["id"].as_str() {
                    self.pending.insert(id.to_owned(), (tool.clone(), args));
                }
                out.push(AdapterEvent::ToolCall {
                    name: tool,
                    summary,
                });
            }
            Some(kind @ ("ObservationEvent" | "UserRejectObservation")) => {
                if let Some(id) = v["action_id"].as_str() {
                    self.pending.remove(id);
                }
                let ok = kind == "ObservationEvent"
                    && v["observation"]["is_error"].as_bool() != Some(true);
                out.push(AdapterEvent::ToolResult {
                    name: v["tool_name"].as_str().unwrap_or_default().to_owned(),
                    ok,
                });
            }
            Some("MessageEvent") if v["source"] == "agent" => {
                out.push(AdapterEvent::AssistantText {
                    chars: u32::try_from(text_of(&v["llm_message"]["content"])).unwrap_or(u32::MAX),
                });
            }
            Some(kind @ ("AgentErrorEvent" | "ConversationErrorEvent")) => {
                let message = v["error"]
                    .as_str()
                    .or_else(|| v["detail"].as_str())
                    .unwrap_or(kind)
                    .to_owned();
                out.push(AdapterEvent::Error {
                    kind: kind.to_owned(),
                    retryable: true,
                    fingerprint: fingerprint(kind, None, &message),
                    message: crate::redact::redact(&message),
                });
            }
            _ => {}
        }
        (out, follow)
    }
}

struct Live {
    conversation: String,
    events: Option<mpsc::Receiver<AdapterEvent>>,
    stop: watch::Sender<bool>,
    exited: watch::Receiver<bool>,
}

/// The adapter.
pub struct OpenHandsAdapter {
    opts: OpenHandsOptions,
    http: reqwest::Client,
    runs: Arc<Mutex<HashMap<RunId, Live>>>,
    servers: Mutex<BTreeMap<String, Vec<String>>>,
    bus: Arc<OnceLock<Arc<dyn ToolBus>>>,
}

impl std::fmt::Debug for OpenHandsAdapter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OpenHandsAdapter")
            .field("base_url", &self.opts.base_url)
            .finish_non_exhaustive()
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A random UUID (v4 layout) for a new conversation.
fn new_uuid() -> String {
    let n = ulid::Ulid::new().0 ^ u128::from(rand_bits());
    let mut b = n.to_be_bytes();
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let h = hex::encode(b);
    format!(
        "{}-{}-{}-{}-{}",
        &h[..8],
        &h[8..12],
        &h[12..16],
        &h[16..20],
        &h[20..]
    )
}

fn rand_bits() -> u64 {
    let mut buf = [0u8; 8];
    let _ = ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut buf);
    u64::from_le_bytes(buf)
}

impl OpenHandsAdapter {
    /// An adapter for the agent-server at `opts.base_url`.
    #[must_use]
    pub fn new(opts: OpenHandsOptions) -> Self {
        Self {
            opts,
            http: reqwest::Client::builder()
                .timeout(Duration::from_secs(60))
                .build()
                .unwrap_or_default(),
            runs: Arc::new(Mutex::new(HashMap::new())),
            servers: Mutex::new(BTreeMap::new()),
            bus: Arc::new(OnceLock::new()),
        }
    }

    /// Connects the supervisor's verdicts (confirmations).
    pub fn connect(&self, bus: Arc<dyn ToolBus>) {
        let _ = self.bus.set(bus);
    }

    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.opts.base_url.trim_end_matches('/'))
    }

    /// The conversation request (`StartConversationRequest` of 1.55).
    #[must_use]
    pub fn conversation_request(&self, spec: &TaskSpec, conversation: &str) -> Value {
        let (provider, _) = spec
            .model
            .split_once('/')
            .unwrap_or(("anthropic", &spec.model));
        let base_url = if provider == "openai" {
            format!(
                "http://{}/openai/r/{}/v1",
                self.opts.relay_from_container, spec.run_id
            )
        } else {
            format!(
                "http://{}/anthropic/r/{}",
                self.opts.relay_from_container, spec.run_id
            )
        };
        let bin = self.opts.agent_bin.display().to_string();
        let mut mcp = serde_json::Map::new();
        mcp.insert("ever".into(), json!({ "command": bin, "args": ["mcp-serve", "--run", spec.run_id], "transport": "stdio" }));
        for (name, command) in lock(&self.servers).iter() {
            if name == "ever" {
                continue;
            }
            let mut args = vec![
                "mcp-exec".to_owned(),
                name.clone(),
                "--run".to_owned(),
                spec.run_id.clone(),
                "--".to_owned(),
            ];
            args.extend(command.iter().cloned());
            mcp.insert(
                name.clone(),
                json!({ "command": bin, "args": args, "transport": "stdio" }),
            );
        }
        let mut body = json!({
            "conversation_id": conversation,
            "agent": {
                "kind": "Agent",
                "llm": { "model": spec.model, "base_url": base_url, "api_key": crate::relay::LOCAL_KEY, "usage_id": "default" },
                "tools": [{ "name": "TerminalTool" }, { "name": "FileEditorTool" }],
                "mcp_config": mcp,
            },
            "workspace": { "working_dir": spec.workdir.display().to_string() },
            "confirmation_policy": { "kind": "AlwaysConfirm" },
            "max_iterations": spec.limits.max_turns.max(50),
        });
        if spec.resume.is_none() {
            body["initial_message"] = json!({ "role": "user", "content": [{ "type": "text", "text": spec.brief.first_message }] });
        }
        body
    }

    /// Starts the agent-server container when it does not answer (rootless Docker as `agent`,
    /// published on loopback only, the per-boot session key). A container that answers but
    /// refuses this boot's key (it outlived a supervisor restart) is replaced.
    async fn ensure_server(&self) {
        let Some(server) = &self.opts.server else {
            return;
        };
        if self
            .http
            .get(self.url("/health"))
            .send()
            .await
            .is_ok_and(|r| r.status().is_success())
        {
            let ours = self
                .http
                .get(self.url("/api/conversations/count"))
                .header("X-Session-API-Key", &self.opts.session_key)
                .send()
                .await
                .map(|r| r.status());
            match ours {
                Ok(s)
                    if s == reqwest::StatusCode::UNAUTHORIZED
                        || s == reqwest::StatusCode::FORBIDDEN =>
                {
                    tracing::info!(
                        "openhands: the running agent-server has another key; replacing it"
                    );
                    let _ = server
                        .launcher
                        .oneshot(crate::launcher::LaunchSpec {
                            name: "openhands_rm".into(),
                            argv: vec![
                                server.docker.display().to_string(),
                                "rm".into(),
                                "-f".into(),
                                "ever-openhands".into(),
                            ],
                            cwd: std::env::temp_dir(),
                            env: server.env.clone(),
                        })
                        .await;
                }
                _ => return,
            }
        }
        let mut argv = vec![
            server.docker.display().to_string(),
            "run".into(),
            "-d".into(),
            "--rm".into(),
            "--name".into(),
            "ever-openhands".into(),
            "-p".into(),
            format!("127.0.0.1:{}:8000", server.port),
            "-e".into(),
            format!("SESSION_API_KEY={}", self.opts.session_key),
        ];
        for m in &server.mounts {
            argv.push("-v".into());
            argv.push(m.clone());
        }
        argv.push(server.image.clone());
        let started = server
            .launcher
            .oneshot(crate::launcher::LaunchSpec {
                name: "openhands_server".into(),
                argv,
                cwd: std::env::temp_dir(),
                env: server.env.clone(),
            })
            .await;
        if let Ok((code, tail)) = started
            && code != 0
        {
            tracing::warn!(code, tail, "openhands: the agent-server did not start");
        }
        for _ in 0..120 {
            if self
                .http
                .get(self.url("/ready"))
                .send()
                .await
                .is_ok_and(|r| r.status().is_success())
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    }

    async fn post(&self, path: &str, body: &Value) -> Result<Value, AdapterError> {
        let r = self
            .http
            .post(self.url(path))
            .header("X-Session-API-Key", &self.opts.session_key)
            .json(body)
            .send()
            .await
            .map_err(|e| AdapterError::Protocol(format!("{path}: {}", e.without_url())))?;
        let status = r.status();
        let v: Value = r.json().await.unwrap_or(Value::Null);
        if !status.is_success() {
            return Err(AdapterError::Protocol(format!("{path}: HTTP {status}")));
        }
        Ok(v)
    }
}

/// The conversation's event loop: map events, answer confirmations, end with `Exited`.
#[allow(clippy::too_many_arguments, reason = "the loop's inputs")]
async fn event_loop(
    ws_url: String,
    key: String,
    run_id: String,
    conversation: String,
    http: reqwest::Client,
    base: String,
    bus: Arc<OnceLock<Arc<dyn ToolBus>>>,
    tx: mpsc::Sender<AdapterEvent>,
    mut stop: watch::Receiver<bool>,
    exited: watch::Sender<bool>,
) {
    let _ = tx
        .send(AdapterEvent::Started {
            session: Some(conversation.clone()),
        })
        .await;
    let request = ws_url.into_client_request().map(|mut r| {
        if let Ok(v) = http::HeaderValue::from_str(&key) {
            r.headers_mut().insert("X-Session-API-Key", v);
        }
        r
    });
    let socket = match request {
        Ok(r) => tokio_tungstenite::connect_async(r)
            .await
            .map(|(s, _)| s)
            .ok(),
        Err(_) => None,
    };
    let mut code = None;
    if let Some(mut socket) = socket {
        let mut mapper = EventMapper::default();
        loop {
            tokio::select! {
                frame = socket.next() => {
                    let Some(Ok(frame)) = frame else { break };
                    let Message::Text(text) = frame else { continue };
                    let Ok(v) = serde_json::from_str::<Value>(&text) else { continue };
                    let (events, follow) = mapper.map(&v);
                    for e in events {
                        let _ = tx.send(e).await;
                    }
                    match follow {
                        Follow::Finished => {
                            code = Some(0);
                            break;
                        }
                        Follow::Confirm => {
                            // Only actions this loop saw can be accepted: a conversation found
                            // already waiting (a reconnect, a resume) is refused, and the agent
                            // asks again with actions the gate sees.
                            let mut refusal = mapper
                                .pending
                                .is_empty()
                                .then(|| "actions this runtime did not see cannot be confirmed".to_owned());
                            for (tool, args) in mapper.pending.values() {
                                let verdict = match bus.get() {
                                    Some(b) => b.pre_tool(&run_id, tool, args.clone()).await,
                                    None => ToolVerdict::Deny("no policy is connected".into()),
                                };
                                if let ToolVerdict::Deny(reason) = verdict {
                                    refusal = Some(reason);
                                    break;
                                }
                            }
                            let path = format!("/api/conversations/{conversation}/events/respond_to_confirmation");
                            let body = match &refusal {
                                None => json!({ "accept": true }),
                                Some(reason) => json!({ "accept": false, "reason": reason }),
                            };
                            let _ = http.post(format!("{base}{path}")).header("X-Session-API-Key", &key).json(&body).send().await;
                            if let Some(reason) = refusal {
                                // A rejection leaves the conversation idle: tell the agent and run on.
                                let note = format!("That action was refused by policy: {reason}. Continue another way, or finish with ever.task_done.");
                                let _ = http
                                    .post(format!("{base}/api/conversations/{conversation}/events"))
                                    .header("X-Session-API-Key", &key)
                                    .json(&json!({ "role": "user", "content": [{ "type": "text", "text": note }], "run": true }))
                                    .send()
                                    .await;
                            }
                        }
                        Follow::Nothing => {}
                    }
                }
                _ = stop.changed() => {
                    let _ = socket.close(None).await;
                    break;
                }
            }
        }
    } else {
        let _ = tx
            .send(AdapterEvent::Error {
                kind: "protocol".into(),
                retryable: true,
                fingerprint: fingerprint("protocol", None, "event socket"),
                message: "the conversation's event socket did not open".into(),
            })
            .await;
    }
    let _ = tx.send(AdapterEvent::Exited { code, signal: None }).await;
    let _ = exited.send(true);
}

#[async_trait]
impl RuntimeAdapter for OpenHandsAdapter {
    fn kind(&self) -> RuntimeKind {
        RuntimeKind::Openhands
    }

    fn capabilities(&self) -> &AdapterCapabilities {
        &CAPABILITIES
    }

    async fn install(&self, release: &ReleaseCtx) -> Result<InstallReport, AdapterError> {
        *lock(&self.servers) = release.mcp_servers.clone();
        Ok(InstallReport::default())
    }

    async fn start_task(&self, spec: TaskSpec) -> Result<RunHandle, AdapterError> {
        self.ensure_server().await;
        let health = self.health().await;
        if health.compat == CompatStatus::Unsupported {
            return Err(AdapterError::Incompatible(health.version));
        }
        if !health.ok {
            return Err(AdapterError::Spawn(
                "the agent-server is not healthy".into(),
            ));
        }
        let conversation = spec.resume.clone().unwrap_or_else(new_uuid);
        let since = time::OffsetDateTime::now_utc() - time::Duration::seconds(2);
        self.post(
            "/api/conversations",
            &self.conversation_request(&spec, &conversation),
        )
        .await?;
        if spec.resume.is_some() {
            self.post(
                &format!("/api/conversations/{conversation}/events"),
                &json!({ "role": "user", "content": [{ "type": "text", "text": spec.brief.first_message }], "run": true }),
            )
            .await?;
        }
        let ws_base = self.opts.base_url.replacen("http", "ws", 1);
        let after = since
            .format(&time::format_description::well_known::Rfc3339)
            .unwrap_or_default();
        let ws_url = format!(
            "{}/sockets/events/{conversation}?resend_mode=since&after_timestamp={}",
            ws_base.trim_end_matches('/'),
            after.replace('+', "%2B").replace(':', "%3A")
        );
        let (tx, rx) = mpsc::channel(512);
        let (stop_tx, stop_rx) = watch::channel(false);
        let (exited_tx, exited_rx) = watch::channel(false);
        tokio::spawn(event_loop(
            ws_url,
            self.opts.session_key.clone(),
            spec.run_id.clone(),
            conversation.clone(),
            self.http.clone(),
            self.opts.base_url.trim_end_matches('/').to_owned(),
            self.bus.clone(),
            tx,
            stop_rx,
            exited_tx,
        ));
        lock(&self.runs).insert(
            spec.run_id.clone(),
            Live {
                conversation: conversation.clone(),
                events: Some(rx),
                stop: stop_tx,
                exited: exited_rx,
            },
        );
        Ok(RunHandle {
            run_id: spec.run_id.clone(),
            pid: None,
            session: Some(conversation),
            tmux_target: format!("run-{}:0", spec.run_id),
        })
    }

    async fn send_message(
        &self,
        run: &RunId,
        msg: RunMessage,
    ) -> Result<MessageDelivery, AdapterError> {
        let conversation = lock(&self.runs)
            .get(run)
            .map(|l| l.conversation.clone())
            .ok_or_else(|| AdapterError::UnknownRun(run.clone()))?;
        self.post(
            &format!("/api/conversations/{conversation}/events"),
            &json!({ "role": "user", "content": [{ "type": "text", "text": msg.render() }], "run": true }),
        )
        .await?;
        Ok(MessageDelivery::Injected)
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
        // View only (IA §6.9): the watch window.
        Ok(SessionAttach {
            tmux_socket: PathBuf::from("/run/ever-instance-agent/tmux/agent.sock"),
            target: format!("run-{run}:0"),
            takeover_cmd: None,
            takeover_env: Vec::new(),
        })
    }

    async fn stop(&self, run: &RunId, mode: StopMode) -> Result<StopOutcome, AdapterError> {
        let Some((conversation, stop, mut exited)) = lock(&self.runs)
            .get(run)
            .map(|l| (l.conversation.clone(), l.stop.clone(), l.exited.clone()))
        else {
            return Err(AdapterError::UnknownRun(run.clone()));
        };
        if *exited.borrow() {
            lock(&self.runs).remove(run);
            return Ok(StopOutcome::AlreadyExited);
        }
        let path = match mode {
            StopMode::AtTurnBoundary { .. } => "pause",
            StopMode::Interrupt | StopMode::Kill => "interrupt",
        };
        let _ = self
            .post(
                &format!("/api/conversations/{conversation}/{path}"),
                &json!({}),
            )
            .await;
        if let StopMode::AtTurnBoundary { grace } = mode {
            let _ = tokio::time::timeout(grace, exited.changed()).await;
        }
        let _ = stop.send(true);
        lock(&self.runs).remove(run);
        Ok(StopOutcome::Stopped {
            session: Some(conversation),
        })
    }

    async fn health(&self) -> AdapterHealth {
        // The supervisor's timers await this: a short deadline per call.
        let quick = Duration::from_secs(5);
        let alive = self
            .http
            .get(self.url("/health"))
            .timeout(quick)
            .send()
            .await
            .is_ok_and(|r| r.status().is_success());
        let version = match self
            .http
            .get(self.url("/server_info"))
            .timeout(quick)
            .send()
            .await
        {
            Ok(r) => r
                .json::<Value>()
                .await
                .ok()
                .and_then(|v| v["version"].as_str().map(str::to_owned))
                .unwrap_or_default(),
            Err(_) => String::new(),
        };
        if !alive {
            return AdapterHealth {
                ok: false,
                version,
                compat: CompatStatus::Missing,
                detail: vec![HealthCheck {
                    name: "alive".into(),
                    ok: false,
                    detail: format!("{} is not answering", self.opts.base_url),
                }],
            };
        }
        let row = compat(COMPAT, &version);
        AdapterHealth {
            ok: row.is_some(),
            compat: if row.is_some() {
                CompatStatus::Supported
            } else {
                CompatStatus::Unsupported
            },
            detail: vec![
                HealthCheck {
                    name: "alive".into(),
                    ok: true,
                    detail: String::new(),
                },
                HealthCheck {
                    name: "compat".into(),
                    ok: row.is_some(),
                    detail: row.map_or_else(
                        || format!("{version} is not in the compat table"),
                        |r| r.protocol.to_owned(),
                    ),
                },
            ],
            version,
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{EventMapper, Follow, new_uuid};
    use crate::adapters::AdapterEvent;

    /// The golden mapping of a conversation's events (agent-server 1.55.1 schemas, confirmation
    /// mode on).
    #[test]
    fn a_recorded_conversation_maps_to_its_golden_events() {
        let lines = include_str!("../../tests/fixtures/openhands/events-1.55.jsonl");
        let golden: Vec<AdapterEvent> = serde_json::from_str(include_str!(
            "../../tests/fixtures/openhands/events-1.55.golden.json"
        ))
        .unwrap();
        let mut m = EventMapper::default();
        let mut events = Vec::new();
        let mut follows = Vec::new();
        for line in lines.lines() {
            let (e, f) = m.map(&serde_json::from_str(line).unwrap());
            events.extend(e);
            follows.push(f);
        }
        assert_eq!(
            events,
            golden,
            "{}",
            serde_json::to_string_pretty(&events).unwrap()
        );
        assert_eq!(follows.iter().filter(|f| **f == Follow::Confirm).count(), 2);
        assert_eq!(follows.last(), Some(&Follow::Finished));
        assert!(m.pending.is_empty(), "every action observed");
    }

    #[test]
    fn the_event_stream_maps_and_confirmations_are_asked_for() {
        let mut m = EventMapper::default();
        let (e, _) = m.map(&json!({"kind": "ConversationStateUpdateEvent", "key": "execution_status", "value": "running"}));
        assert_eq!(e, vec![AdapterEvent::TurnStarted { turn: 1 }]);
        let (e, _) = m.map(
            &json!({"kind": "ActionEvent", "source": "agent", "id": "a1", "tool_name": "terminal",
            "tool_call": {"arguments": "{\"command\": \"git push --force\"}"}}),
        );
        assert_eq!(
            e,
            vec![AdapterEvent::ToolCall {
                name: "terminal".into(),
                summary: "git push --force".into()
            }]
        );
        let (_, f) = m.map(&json!({"kind": "ConversationStateUpdateEvent", "key": "execution_status", "value": "waiting_for_confirmation"}));
        assert_eq!(f, Follow::Confirm);
        assert_eq!(m.pending["a1"].1["command"], "git push --force");
        let (e, _) = m.map(
            &json!({"kind": "UserRejectObservation", "action_id": "a1", "tool_name": "terminal"}),
        );
        assert_eq!(
            e,
            vec![AdapterEvent::ToolResult {
                name: "terminal".into(),
                ok: false
            }]
        );
        assert!(m.pending.is_empty());
        let (e, f) = m.map(&json!({"kind": "ConversationStateUpdateEvent", "key": "execution_status", "value": "finished"}));
        assert_eq!(
            e,
            vec![AdapterEvent::TurnEnded { turn: 1 }, AdapterEvent::Idle]
        );
        assert_eq!(f, Follow::Finished);
        let id = new_uuid();
        assert_eq!(id.len(), 36);
        assert_eq!(&id[14..15], "4");
    }
}
