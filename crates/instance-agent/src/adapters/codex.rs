//! The `codex` adapter (IA §6.5; spec 016 decision 23): `codex exec --json` with the brief on
//! stdin, `exec … resume <session> -` to continue, the per-run relay URL and the `ever` MCP server
//! passed with `-c` overrides, `CODEX_HOME` rendered by `install()`. Mid-run messages are
//! `ResumeOnly`; there is no pre-tool hook (the gate catches `request_action`, git and egress
//! layers carry the rest, as IA says).

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use ever_one_instance_proto::routes::RuntimeKind;
use serde_json::Value;
use tokio::sync::mpsc;

use super::claude_code::{Compat, compat};
use super::process::{Harness, spawn, version_of};
use super::{
    AdapterCapabilities, AdapterError, AdapterEvent, AdapterHealth, AttachMode, CompatStatus,
    EventStream, FileOp, HealthCheck, InstallReport, MessageDelivery, MidRunMessages, ReleaseCtx,
    RunHandle, RunId, RunMessage, RuntimeAdapter, SandboxKind, SessionAttach, StopMode,
    StopOutcome, TaskSpec, UsageSample, fingerprint,
};
use crate::launcher::{LaunchSpec, Launcher};

/// The Codex versions this adapter has mapped (the image pins 0.163.0).
pub const COMPAT: &[Compat] = &[Compat {
    min: (0, 160, 0),
    max: (0, 170, 0),
    protocol: "exec-json/0.163",
}];

/// How long the harness's sandbox may take to start around `true` (usually half a second).
const SANDBOX_CHECK: Duration = Duration::from_mins(1);

/// What to do where the sandbox cannot start. The kernel of Ubuntu 24.04 and later lets a program
/// build one only where an `AppArmor` profile says so; the one for `/usr/bin/bwrap` comes with 26.04
/// and has to be put in place on 24.04.
const SANDBOX_HELP: &str = "Install the package `bubblewrap` on it. On Ubuntu 24.04 also install \
    `apparmor-profiles`, copy /usr/share/apparmor/extra-profiles/bwrap-userns-restrict to \
    /etc/apparmor.d/ and reload AppArmor. Work goes on by itself once the sandbox starts.";

/// What the health check's sandbox probe keeps of a refused start's environment: where codex
/// lives and where it finds its programs. A run's own values, its keys among them, are not kept
/// past the start they came with.
const PROBE_ENV: [&str; 3] = ["HOME", "CODEX_HOME", "PATH"];

fn probe_env(env: &[(String, String)]) -> Vec<(String, String)> {
    env.iter()
        .filter(|(name, _)| PROBE_ENV.contains(&name.as_str()))
        .cloned()
        .collect()
}

static CAPABILITIES: AdapterCapabilities = AdapterCapabilities {
    streaming_events: true,
    mid_run_messages: MidRunMessages::ResumeOnly,
    resume: true,
    pre_tool_policy: false,
    mcp: true,
    native_skills: false,
    sandbox: SandboxKind::VmUser,
    interactive_takeover: true,
    providers: &["openai"],
};

/// The adapter's configuration.
#[derive(Debug, Clone)]
pub struct CodexOptions {
    /// `codex`.
    pub binary: PathBuf,
    /// `ever-instance-agent`.
    pub agent_bin: PathBuf,
    /// `CODEX_HOME` (`/home/agent/.codex`).
    pub codex_home: PathBuf,
    /// Where `install()` renders `config.toml` and `AGENTS.md` (`/srv/agent/runtime/codex`).
    pub rendered: PathBuf,
    /// The relay's `host:port`.
    pub relay: String,
    /// `workspace-write`.
    pub sandbox_mode: String,
    /// `/run/ever-instance-agent/mcp.sock`.
    pub mcp_socket: PathBuf,
}

struct Live {
    harness: Harness,
    events: Option<mpsc::Receiver<AdapterEvent>>,
    session: Arc<Mutex<Option<String>>>,
    /// The interactive harness of a take-over (`resume <session>` is appended).
    interactive: Vec<String>,
    /// The run's environment (the take-over window gets it too).
    env: Vec<(String, String)>,
}

/// The adapter.
pub struct CodexAdapter {
    opts: CodexOptions,
    launcher: Arc<dyn Launcher>,
    runs: Mutex<HashMap<RunId, Live>>,
    version: Mutex<Option<String>>,
    servers: Mutex<BTreeMap<String, Vec<String>>>,
    /// What the health check probes the sandbox with ([`probe_env`] of the start that was refused
    /// because the sandbox did not work); `None` while it works.
    no_sandbox: Mutex<Option<Vec<(String, String)>>>,
}

impl std::fmt::Debug for CodexAdapter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CodexAdapter").finish_non_exhaustive()
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A TOML string (the `-c` override values are parsed as TOML).
fn toml_str(s: &str) -> String {
    toml::Value::String(s.to_owned()).to_string()
}

fn toml_array(items: &[String]) -> String {
    toml::Value::Array(
        items
            .iter()
            .map(|s| toml::Value::String(s.clone()))
            .collect(),
    )
    .to_string()
}

/// Maps `codex exec --json` lines to adapter events (IA §6.5).
#[derive(Debug, Default)]
pub struct ExecParser {
    turn: u32,
    /// The thread (session) id.
    pub session: Option<String>,
}

fn item_tool(item: &Value) -> Option<String> {
    match item["type"].as_str()? {
        "mcp_tool_call" => Some(format!(
            "mcp__{}__{}",
            item["server"].as_str().unwrap_or_default(),
            item["tool"].as_str().unwrap_or_default()
        )),
        "command_execution" => Some("Bash".to_owned()),
        "web_search" => Some("WebSearch".to_owned()),
        _ => None,
    }
}

impl ExecParser {
    /// One stdout line.
    pub fn feed(&mut self, line: &str) -> Vec<AdapterEvent> {
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        let item = &v["item"];
        match v["type"].as_str() {
            Some("thread.started") => {
                self.session = v["thread_id"].as_str().map(str::to_owned);
                out.push(AdapterEvent::Started {
                    session: self.session.clone(),
                });
            }
            Some("turn.started") => {
                self.turn += 1;
                out.push(AdapterEvent::TurnStarted { turn: self.turn });
            }
            Some("item.started") => {
                if let Some(name) = item_tool(item) {
                    let summary = item["command"]
                        .as_str()
                        .map(|c| crate::redact::redact(c).chars().take(120).collect())
                        .unwrap_or_default();
                    out.push(AdapterEvent::ToolCall { name, summary });
                }
            }
            Some("item.completed") => match item["type"].as_str() {
                Some("agent_message") => {
                    let chars = item["text"].as_str().map_or(0, |t| t.chars().count());
                    out.push(AdapterEvent::AssistantText {
                        chars: u32::try_from(chars).unwrap_or(u32::MAX),
                    });
                }
                Some("file_change") => {
                    for change in item["changes"].as_array().into_iter().flatten() {
                        let op = match change["kind"].as_str() {
                            Some("add") => FileOp::Created,
                            Some("delete") => FileOp::Deleted,
                            _ => FileOp::Modified,
                        };
                        if let Some(path) = change["path"].as_str() {
                            out.push(AdapterEvent::FileChanged {
                                path: PathBuf::from(path),
                                op,
                            });
                        }
                    }
                }
                _ => {
                    if let Some(name) = item_tool(item) {
                        let ok = match item["type"].as_str() {
                            Some("command_execution") => item["exit_code"].as_i64() == Some(0),
                            _ => item["status"].as_str() == Some("completed"),
                        };
                        out.push(AdapterEvent::ToolResult { name, ok });
                    }
                }
            },
            Some("turn.completed") => {
                let u = &v["usage"];
                let n = |x: &Value| x.as_u64().unwrap_or(0);
                let cached = n(&u["cached_input_tokens"]);
                out.push(AdapterEvent::Usage(UsageSample {
                    model: String::new(),
                    input: n(&u["input_tokens"]).saturating_sub(cached),
                    output: n(&u["output_tokens"]),
                    cache_read: cached,
                    cache_write: n(&u["cache_write_input_tokens"]),
                }));
                out.push(AdapterEvent::TurnEnded { turn: self.turn });
                out.push(AdapterEvent::Idle);
            }
            Some("turn.failed" | "error") => {
                let message = v["error"]["message"]
                    .as_str()
                    .or_else(|| v["message"].as_str())
                    .unwrap_or("codex error")
                    .to_owned();
                out.push(AdapterEvent::Error {
                    kind: "codex".into(),
                    retryable: true,
                    fingerprint: fingerprint("codex", None, &message),
                    message: crate::redact::redact(&message),
                });
                if v["type"] == "turn.failed" {
                    out.push(AdapterEvent::TurnEnded { turn: self.turn });
                }
            }
            _ => {}
        }
        out
    }
}

impl CodexAdapter {
    /// Copies the rendered `config.toml` and `AGENTS.md` into `CODEX_HOME`, as the harness user,
    /// before each run (an edit the agent made there does not outlive its run).
    async fn seed_home(
        &self,
        spec: &TaskSpec,
        env: &[(String, String)],
    ) -> Result<(), AdapterError> {
        // An override the agent left there would outrank the release's instructions.
        let _ = self
            .launcher
            .oneshot(LaunchSpec {
                name: format!(
                    "codex_home_{}",
                    ulid::Ulid::new().to_string().to_lowercase()
                ),
                argv: vec![
                    "rm".into(),
                    "-f".into(),
                    self.opts
                        .codex_home
                        .join("AGENTS.override.md")
                        .display()
                        .to_string(),
                ],
                cwd: spec.workdir.clone(),
                env: env.to_vec(),
            })
            .await;
        for file in ["config.toml", "AGENTS.md"] {
            let (code, tail) = self
                .launcher
                .oneshot(LaunchSpec {
                    name: format!(
                        "codex_home_{}",
                        ulid::Ulid::new().to_string().to_lowercase()
                    ),
                    argv: vec![
                        "install".into(),
                        "-D".into(),
                        "-m".into(),
                        "0644".into(),
                        self.opts.rendered.join(file).display().to_string(),
                        self.opts.codex_home.join(file).display().to_string(),
                    ],
                    cwd: spec.workdir.clone(),
                    env: env.to_vec(),
                })
                .await
                .map_err(|e| AdapterError::Spawn(format!("{e:#}")))?;
            if code != 0 {
                return Err(AdapterError::Spawn(format!(
                    "CODEX_HOME/{file} could not be written: {tail}"
                )));
            }
        }
        Ok(())
    }

    /// An adapter launching through `launcher`.
    #[must_use]
    pub fn new(opts: CodexOptions, launcher: Arc<dyn Launcher>) -> Self {
        Self {
            opts,
            launcher,
            runs: Mutex::new(HashMap::new()),
            version: Mutex::new(None),
            servers: Mutex::new(BTreeMap::new()),
            no_sandbox: Mutex::new(None),
        }
    }

    async fn detected(&self) -> Option<String> {
        if let Some(v) = lock(&self.version).clone() {
            return Some(v);
        }
        let v = version_of(&self.opts.binary).await?;
        *lock(&self.version) = Some(v.clone());
        Some(v)
    }

    /// The keys that shape the harness's sandbox, for a run and for the check before it.
    fn sandbox_overrides(&self) -> [String; 2] {
        [
            format!("sandbox_mode={}", toml_str(&self.opts.sandbox_mode)),
            "sandbox_workspace_write.network_access=true".to_owned(),
        ]
    }

    /// Starts the harness's own sandbox around `true`, as its user and with a run's settings.
    ///
    /// Where the machine does not let it start, every command of a run fails, only the model is told,
    /// and the run still ends as completed. So such a run is refused before it begins.
    async fn sandbox_starts(
        &self,
        cwd: &Path,
        env: &[(String, String)],
    ) -> Result<(), AdapterError> {
        let mut argv = vec![self.opts.binary.display().to_string(), "sandbox".to_owned()];
        for o in self.sandbox_overrides() {
            argv.extend(["-c".to_owned(), o]);
        }
        argv.extend(["--".to_owned(), "true".to_owned()]);
        let name = format!(
            "codex_sandbox_{}",
            ulid::Ulid::new().to_string().to_lowercase()
        );
        let checked = self.launcher.oneshot(LaunchSpec {
            name: name.clone(),
            argv,
            cwd: cwd.to_path_buf(),
            env: env.to_vec(),
        });
        let why = match tokio::time::timeout(SANDBOX_CHECK, checked).await {
            Ok(Ok((0, _))) => {
                *lock(&self.no_sandbox) = None;
                return Ok(());
            }
            Ok(Ok((code, tail))) => format!("exit {code}: {tail}"),
            Ok(Err(e)) => return Err(AdapterError::Spawn(format!("{e:#}"))),
            Err(_) => {
                self.launcher.stop(&name).await;
                format!("no answer within {} s", SANDBOX_CHECK.as_secs())
            }
        };
        *lock(&self.no_sandbox) = Some(probe_env(env));
        Err(AdapterError::Refused(format!(
            "the sandbox of codex cannot start on this machine, so none of its commands would run \
             ({why}). {SANDBOX_HELP}"
        )))
    }

    /// The command line of a run (IA §6.5): `-c` overrides carry the run's relay URL and MCP
    /// servers (each with `--run`, approved: the gate is the supervisor's).
    #[must_use]
    pub fn argv(&self, spec: &TaskSpec) -> Vec<String> {
        let mut args = vec![
            self.opts.binary.display().to_string(),
            "exec".into(),
            "--json".into(),
            "--skip-git-repo-check".into(),
        ];
        args.extend(self.common(spec));
        if let Some(session) = &spec.resume {
            args.push("resume".into());
            args.push(session.clone());
        }
        args.push("-".into());
        args
    }

    /// The interactive harness of a take-over (IA §12): the TUI with the run's provider, sandbox
    /// and MCP servers; `resume <session>` is added at attach.
    #[must_use]
    pub fn interactive(&self, spec: &TaskSpec) -> Vec<String> {
        let mut args = vec![self.opts.binary.display().to_string()];
        args.extend(self.common(spec));
        args
    }

    /// The flags both share: the worktree, the model, the sandbox as a flag (a profile in a
    /// release's fragment cannot outrank it) and the `-c` keys the runtime owns.
    fn common(&self, spec: &TaskSpec) -> Vec<String> {
        let model = spec
            .model
            .split_once('/')
            .map_or(spec.model.as_str(), |(_, m)| m)
            .to_owned();
        let mut args = vec![
            "--cd".into(),
            spec.workdir.display().to_string(),
            "--model".into(),
            model,
            "--sandbox".into(),
            self.opts.sandbox_mode.clone(),
        ];
        let bin = self.opts.agent_bin.display().to_string();
        let mut overrides = vec![
            "model_provider=\"ever\"".to_owned(),
            format!(
                "model_providers.ever={{name=\"Ever relay\",base_url={},env_key=\"OPENAI_API_KEY\",wire_api=\"responses\"}}",
                toml_str(&format!(
                    "http://{}/openai/r/{}/v1",
                    self.opts.relay, spec.run_id
                ))
            ),
            "approval_policy=\"never\"".to_owned(),
        ];
        overrides.extend(self.sandbox_overrides());
        overrides.push(format!(
                "mcp_servers.ever={{command={},args={},env={{EVER_MCP_SOCKET={}}},default_tools_approval_mode=\"approve\"}}",
                toml_str(&bin),
                toml_array(&["mcp-serve".into(), "--run".into(), spec.run_id.clone()]),
                toml_str(&self.opts.mcp_socket.display().to_string())
            ));
        for (name, command) in lock(&self.servers).iter() {
            if name == "ever" {
                continue;
            }
            let mut a = vec![
                "mcp-exec".to_owned(),
                name.clone(),
                "--run".to_owned(),
                spec.run_id.clone(),
                "--".to_owned(),
            ];
            a.extend(command.iter().cloned());
            overrides.push(format!(
                "mcp_servers.{name}={{command={},args={},env={{EVER_MCP_SOCKET={}}},default_tools_approval_mode=\"approve\"}}",
                toml_str(&bin),
                toml_array(&a),
                toml_str(&self.opts.mcp_socket.display().to_string())
            ));
        }
        for o in overrides {
            args.push("-c".into());
            args.push(o);
        }
        args
    }
}

fn write(path: &Path, bytes: &[u8]) -> Result<(), AdapterError> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| AdapterError::Spawn(format!("{}: {e}", parent.display())))?;
    }
    std::fs::write(path, bytes).map_err(|e| AdapterError::Spawn(format!("{}: {e}", path.display())))
}

#[async_trait]
impl RuntimeAdapter for CodexAdapter {
    fn kind(&self) -> RuntimeKind {
        RuntimeKind::Codex
    }

    fn capabilities(&self) -> &AdapterCapabilities {
        &CAPABILITIES
    }

    async fn install(&self, release: &ReleaseCtx) -> Result<InstallReport, AdapterError> {
        *lock(&self.servers) = release.mcp_servers.clone();
        let fragment =
            std::fs::read_to_string(release.dir.join("runtimes/codex/config.fragment.toml"))
                .unwrap_or_default();
        // The release's fragment first; the keys the runtime owns are passed per run with `-c`
        // (they win over the file), so nothing here can widen them.
        let config = format!(
            "# Rendered by ever-instance-agent from {} (IA §6.5).\n{fragment}\n",
            release.label
        );
        // Rendered where the supervisor writes and `agent` reads; each run copies them into
        // `CODEX_HOME` (the harness user's home, which the supervisor cannot write).
        let files = [
            (self.opts.rendered.join("config.toml"), config.into_bytes()),
            (
                self.opts.rendered.join("AGENTS.md"),
                release.system_prompt.clone().into_bytes(),
            ),
        ];
        let mut report = InstallReport::default();
        for (path, bytes) in files {
            write(&path, &bytes)?;
            report.rendered.push(path);
        }
        Ok(report)
    }

    async fn start_task(&self, spec: TaskSpec) -> Result<RunHandle, AdapterError> {
        let version = self
            .detected()
            .await
            .ok_or_else(|| AdapterError::Spawn("codex is not installed".into()))?;
        if compat(COMPAT, &version).is_none() {
            return Err(AdapterError::Incompatible(version));
        }
        let mut env = spec.env.clone();
        env.push((
            "CODEX_HOME".to_owned(),
            self.opts.codex_home.display().to_string(),
        ));
        self.seed_home(&spec, &env).await?;
        self.sandbox_starts(&spec.workdir, &env).await?;
        let (harness, mut lines) = spawn(
            &*self.launcher,
            LaunchSpec {
                name: spec.run_id.clone(),
                argv: self.argv(&spec),
                cwd: spec.workdir.clone(),
                env: env.clone(),
            },
        )
        .await
        .map_err(|e| AdapterError::Spawn(format!("{e:#}")))?;
        // `-` reads the prompt to EOF: the brief, then stdin closes.
        if !harness.write_line(&spec.brief.first_message).await {
            return Err(AdapterError::Spawn("codex closed stdin at once".into()));
        }
        harness.close_stdin().await;
        let (tx, rx) = mpsc::channel(512);
        let session = Arc::new(Mutex::new(spec.resume.clone()));
        let sess = session.clone();
        let h = harness.clone();
        tokio::spawn(async move {
            let mut parser = ExecParser::default();
            while let Some(line) = lines.recv().await {
                for e in parser.feed(&line) {
                    let _ = tx.send(e).await;
                }
                if let Some(s) = &parser.session {
                    *lock(&sess) = Some(s.clone());
                }
            }
            let code = h.wait_exit(Duration::from_secs(30)).await.flatten();
            if code.is_some_and(|c| c != 0) {
                let tail = h.stderr_tail();
                let _ = tx
                    .send(AdapterEvent::Error {
                        kind: "exit".into(),
                        retryable: true,
                        fingerprint: fingerprint("exit", code, &tail),
                        message: tail,
                    })
                    .await;
            }
            let _ = tx.send(AdapterEvent::Exited { code, signal: None }).await;
        });
        let pid = harness.pid;
        lock(&self.runs).insert(
            spec.run_id.clone(),
            Live {
                harness,
                events: Some(rx),
                session: session.clone(),
                interactive: self.interactive(&spec),
                env,
            },
        );
        Ok(RunHandle {
            run_id: spec.run_id.clone(),
            pid,
            session: lock(&session).clone(),
            tmux_target: format!("run-{}:1", spec.run_id),
        })
    }

    async fn send_message(
        &self,
        run: &RunId,
        _msg: RunMessage,
    ) -> Result<MessageDelivery, AdapterError> {
        if !lock(&self.runs).contains_key(run) {
            return Err(AdapterError::UnknownRun(run.clone()));
        }
        Ok(MessageDelivery::QueuedForResume)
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
        mode: AttachMode,
    ) -> Result<SessionAttach, AdapterError> {
        let (session, interactive, env) = lock(&self.runs)
            .get(run)
            .map(|l| {
                (
                    lock(&l.session).clone(),
                    l.interactive.clone(),
                    l.env.clone(),
                )
            })
            .ok_or_else(|| AdapterError::UnknownRun(run.clone()))?;
        Ok(SessionAttach {
            tmux_socket: PathBuf::from("/run/ever-instance-agent/tmux/agent.sock"),
            target: format!("run-{run}:1"),
            takeover_cmd: (mode == AttachMode::Takeover).then(|| {
                let mut cmd = interactive;
                cmd.push("resume".to_owned());
                cmd.extend(session);
                cmd
            }),
            takeover_env: env,
        })
    }

    async fn stop(&self, run: &RunId, mode: StopMode) -> Result<StopOutcome, AdapterError> {
        let Some((harness, session)) = lock(&self.runs)
            .get(run)
            .map(|l| (l.harness.clone(), lock(&l.session).clone()))
        else {
            return Err(AdapterError::UnknownRun(run.clone()));
        };
        let already = harness.exited().is_some();
        if !already {
            // stdin is closed already: the turn boundary is the process's end.
            let mode = match mode {
                StopMode::AtTurnBoundary { grace } => {
                    if harness.wait_exit(grace).await.is_some() {
                        StopMode::Kill
                    } else {
                        StopMode::Interrupt
                    }
                }
                m => m,
            };
            if harness.exited().is_none() {
                harness.stop(mode).await;
            }
        }
        lock(&self.runs).remove(run);
        Ok(if already {
            StopOutcome::AlreadyExited
        } else {
            StopOutcome::Stopped { session }
        })
    }

    async fn health(&self) -> AdapterHealth {
        let Some(version) = self.detected().await else {
            return AdapterHealth {
                ok: false,
                version: String::new(),
                compat: CompatStatus::Missing,
                detail: vec![HealthCheck {
                    name: "binary".into(),
                    ok: false,
                    detail: format!("{} not found", self.opts.binary.display()),
                }],
            };
        };
        let row = compat(COMPAT, &version);
        let mut detail = vec![HealthCheck {
            name: "compat".into(),
            ok: row.is_some(),
            detail: row.map_or_else(
                || format!("{version} is not in the compat table"),
                |r| r.protocol.to_owned(),
            ),
        }];
        // After a refused start, until the sandbox works again (`CODEX_HOME` is there by then).
        let refused = lock(&self.no_sandbox).clone();
        if let Some(env) = refused {
            let again = self.sandbox_starts(&self.opts.codex_home, &env).await;
            detail.push(HealthCheck {
                name: "sandbox".into(),
                ok: again.is_ok(),
                detail: again.err().map_or_else(String::new, |e| e.to_string()),
            });
        }
        AdapterHealth {
            ok: detail.iter().all(|c| c.ok),
            compat: if row.is_some() {
                CompatStatus::Supported
            } else {
                CompatStatus::Unsupported
            },
            detail,
            version,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};

    use async_trait::async_trait;

    use super::{COMPAT, CodexAdapter, CodexOptions, ExecParser, lock};
    use crate::adapters::claude_code::compat;
    use crate::adapters::{
        AdapterError, AdapterEvent, RenderedBrief, RunLimits, RuntimeAdapter as _, TaskSpec,
    };
    use crate::launcher::{LaunchSpec, Launcher, Process};

    /// A machine whose kernel lets the harness's sandbox start, or not; it starts nothing.
    #[derive(Default)]
    struct Machine {
        sandbox_works: AtomicBool,
        started: Mutex<Vec<Vec<String>>>,
        /// The environment of each sandbox check.
        checked_with: Mutex<Vec<Vec<(String, String)>>>,
    }

    #[async_trait]
    impl Launcher for Machine {
        async fn spawn(&self, spec: LaunchSpec) -> anyhow::Result<Process> {
            lock(&self.started).push(spec.argv);
            anyhow::bail!("nothing runs in this test")
        }

        async fn oneshot(&self, spec: LaunchSpec) -> anyhow::Result<(i32, String)> {
            let sandbox = spec.argv.get(1).is_some_and(|a| a == "sandbox");
            if sandbox {
                lock(&self.checked_with).push(spec.env);
            }
            lock(&self.started).push(spec.argv);
            Ok(if sandbox && !self.sandbox_works.load(Ordering::SeqCst) {
                (1, "bwrap: setting up uid map: Permission denied".to_owned())
            } else {
                (0, String::new())
            })
        }
    }

    fn a_run() -> TaskSpec {
        TaskSpec {
            task_id: "t1".into(),
            run_id: "r1".into(),
            class: "code".into(),
            model: "openai/gpt-5-codex".into(),
            fallbacks: Vec::new(),
            brief: RenderedBrief::default(),
            workdir: PathBuf::from("/srv/work/t1/acme__web"),
            extra_dirs: Vec::new(),
            resume: None,
            limits: RunLimits::default(),
            env: vec![
                ("HOME".into(), "/home/agent".into()),
                ("PATH".into(), "/usr/local/bin:/usr/bin:/bin".into()),
                ("OPENAI_API_KEY".into(), "the-run-key".into()),
            ],
        }
    }

    /// Where the sandbox cannot start, a run would do nothing and end as completed. It is refused
    /// before the harness starts, with what to do, and the runtime is healthy again once the sandbox
    /// works.
    #[tokio::test]
    async fn a_run_is_refused_while_the_sandbox_cannot_start() {
        let machine = Arc::new(Machine::default());
        let adapter = CodexAdapter::new(
            CodexOptions {
                binary: "codex".into(),
                agent_bin: "ever-instance-agent".into(),
                codex_home: "/home/agent/.codex".into(),
                rendered: "/srv/agent/runtime/codex".into(),
                relay: "127.0.0.1:1".into(),
                sandbox_mode: "workspace-write".into(),
                mcp_socket: "/run/mcp.sock".into(),
            },
            machine.clone(),
        );
        *lock(&adapter.version) = Some("0.163.0".into());
        let harness_starts = || {
            lock(&machine.started)
                .iter()
                .filter(|argv| argv.get(1).is_some_and(|a| a == "exec"))
                .count()
        };

        let refused = adapter.start_task(a_run()).await;
        let Err(AdapterError::Refused(why)) = refused else {
            panic!("not refused: {refused:?}");
        };
        assert!(
            why.contains("setting up uid map: Permission denied"),
            "{why}"
        );
        assert!(why.contains("Install the package `bubblewrap`"), "{why}");
        assert_eq!(harness_starts(), 0, "the harness never started");
        // Checked with the settings a run gets.
        let check = lock(&machine.started).last().unwrap().join(" ");
        assert_eq!(
            check,
            "codex sandbox -c sandbox_mode=\"workspace-write\" \
             -c sandbox_workspace_write.network_access=true -- true"
        );

        // The health check, as often as it runs, says so until the sandbox works.
        for _ in 0..2 {
            let health = adapter.health().await;
            assert!(!health.ok, "{health:?}");
            assert!(health.detail.iter().any(|c| c.name == "sandbox" && !c.ok));
        }
        // The start's check had the run's environment; the health check keeps only where codex
        // lives and finds its programs, never the run's key.
        let names = |env: &[(String, String)]| -> Vec<String> {
            env.iter().map(|(name, _)| name.clone()).collect()
        };
        let checks = lock(&machine.checked_with).clone();
        assert_eq!(
            names(&checks[0]),
            ["HOME", "PATH", "OPENAI_API_KEY", "CODEX_HOME"]
        );
        for probe in &checks[1..] {
            assert_eq!(names(probe), ["HOME", "PATH", "CODEX_HOME"]);
        }
        machine.sandbox_works.store(true, Ordering::SeqCst);
        assert!(adapter.health().await.ok);
        // Now the run gets as far as the harness.
        let started = adapter.start_task(a_run()).await;
        assert!(
            matches!(started, Err(AdapterError::Spawn(_))),
            "{started:?}"
        );
        assert_eq!(harness_starts(), 1);
    }

    /// The golden mapping of a recorded `codex exec --json` run (0.163.0, MCP tools approved).
    #[test]
    fn a_recorded_exec_stream_maps_to_its_golden_events() {
        let lines = include_str!("../../tests/fixtures/codex/exec-json-0.163.jsonl");
        let golden: Vec<AdapterEvent> = serde_json::from_str(include_str!(
            "../../tests/fixtures/codex/exec-json-0.163.golden.json"
        ))
        .unwrap();
        let mut parser = ExecParser::default();
        let events: Vec<AdapterEvent> = lines.lines().flat_map(|l| parser.feed(l)).collect();
        assert_eq!(
            events,
            golden,
            "{}",
            serde_json::to_string_pretty(&events).unwrap()
        );
        assert_eq!(
            parser.session.as_deref(),
            Some("01a170e0-0000-7000-8000-000000000001")
        );
        assert!(compat(COMPAT, "codex-cli 0.163.0").is_some());
        assert!(compat(COMPAT, "codex-cli 0.200.0").is_none());
    }
}
